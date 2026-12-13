//! Incremental server-sent event framing shared by Pi Messages and Mistral.

/// Decode SSE data lines incrementally, retaining the final frame at EOF.
#[derive(Default)]
pub(crate) struct SseDataDecoder {
    utf8: crate::api::shared::text_decode::StreamTextDecoder,
    line: String,
    data: Vec<String>,
    started: bool,
    after_cr: bool,
}

impl SseDataDecoder {
    pub(crate) fn push(&mut self, bytes: &[u8]) -> Vec<String> {
        let text = self.utf8.push(bytes);
        self.decode(&text)
    }

    pub(crate) fn finish(&mut self) -> Vec<String> {
        let text = self.utf8.finish();
        let mut events = self.decode(&text);
        self.finish_line(&mut events);
        self.finish_event(&mut events);
        events
    }

    fn decode(&mut self, text: &str) -> Vec<String> {
        let text = if !text.is_empty() && !std::mem::replace(&mut self.started, true) {
            text.strip_prefix('\u{feff}').unwrap_or(text)
        } else {
            text
        };
        let mut start = 0;
        let mut events = Vec::new();
        for (index, byte) in text.bytes().enumerate() {
            if std::mem::replace(&mut self.after_cr, byte == b'\r') && byte == b'\n' {
                start = index + 1;
                continue;
            }
            if matches!(byte, b'\r' | b'\n') {
                self.line.push_str(&text[start..index]);
                self.finish_line(&mut events);
                start = index + 1;
            }
        }
        self.line.push_str(&text[start..]);
        events
    }

    fn finish_line(&mut self, events: &mut Vec<String>) {
        if self.line.is_empty() {
            self.finish_event(events);
        } else {
            let (field, value) = self.line.split_once(':').unwrap_or((&self.line, ""));
            if field == "data" {
                self.data
                    .push(value.strip_prefix(' ').unwrap_or(value).to_owned());
            }
            self.line.clear();
        }
    }

    fn finish_event(&mut self, events: &mut Vec<String>) {
        if !self.data.is_empty() {
            events.push(self.data.join("\n"));
            self.data.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::SseDataDecoder;

    #[test]
    fn sse_line_endings_and_unterminated_final_frame_survive_any_byte_split() {
        let body = "\u{feff}: header\r\ndata: 中文\r\n\r\ndata:first\n\rdata: second\rdata: third";
        for split in 0..=body.len() {
            let mut decoder = SseDataDecoder::default();
            let (first, second) = body.as_bytes().split_at(split);
            let mut frames = decoder.push(first);
            frames.extend(decoder.push(second));
            frames.extend(decoder.finish());
            assert_eq!(
                frames,
                ["中文", "first", "second\nthird"],
                "split at byte {split}"
            );
        }
    }
}
