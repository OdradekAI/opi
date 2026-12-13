use std::sync::{Arc, Mutex};

const BLOCK_BYTES: usize = 4096;

/// Earlier events own just the blocks available when their prefix was captured.
#[derive(Debug, Default)]
pub(crate) struct DraftText {
    tail: Option<Arc<Block>>,
    len: usize,
    tail_len: usize,
}

#[derive(Debug)]
struct Block {
    previous: Option<Arc<Self>>,
    text: Mutex<String>,
}

impl Drop for Block {
    fn drop(&mut self) {
        let mut previous = self.previous.take();
        while let Some(mut block) = previous.and_then(Arc::into_inner) {
            previous = block.previous.take();
        }
    }
}

impl DraftText {
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn append(&mut self, mut text: &str) {
        self.len += text.len();
        while !text.is_empty() {
            // Keep each block valid UTF-8 so rebuilding a preview can copy
            // strings directly, even when a code point straddles the limit.
            let mut count = text.floor_char_boundary(text.len().min(BLOCK_BYTES - self.tail_len));
            if self.tail.is_none() || count == 0 {
                self.tail = Some(Arc::new(Block {
                    previous: self.tail.take(),
                    text: Mutex::new(String::new()),
                }));
                self.tail_len = 0;
                count = text.floor_char_boundary(text.len().min(BLOCK_BYTES));
            }
            let (block_text, remaining) = text.split_at(count);
            self.tail
                .as_ref()
                .expect("append has a tail block")
                .text
                .lock()
                .expect("argument block lock")
                .push_str(block_text);
            self.tail_len += count;
            text = remaining;
        }
    }

    pub(crate) fn prefix(&self) -> DraftPrefix {
        DraftPrefix {
            tail: self.tail.clone(),
            len: self.len(),
            tail_len: self.tail_len,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct DraftPrefix {
    tail: Option<Arc<Block>>,
    len: usize,
    tail_len: usize,
}

impl DraftPrefix {
    #[cfg(any(
        feature = "provider-anthropic",
        feature = "provider-bedrock",
        feature = "provider-openai-responses-shared"
    ))]
    pub(crate) fn same_snapshot(&self, other: &Self) -> bool {
        self.len == other.len
            && self.tail_len == other.tail_len
            && match (&self.tail, &other.tail) {
                (Some(left), Some(right)) => Arc::ptr_eq(left, right),
                (None, None) => true,
                _ => false,
            }
    }

    pub(crate) fn materialize(&self) -> String {
        let mut output = String::new();
        self.materialize_into("", &mut output);
        output
    }

    pub(crate) fn materialize_into(&self, suffix: &str, output: &mut String) {
        self.refresh_into(None, suffix, output);
    }

    /// Refresh a buffer holding the previous prefix and its former suffix.
    /// The same append-only block proves that only its visible end can differ.
    pub(crate) fn refresh_into(
        &self,
        previous: Option<&Self>,
        suffix: &str,
        output: &mut String,
    ) -> usize {
        if let Some(previous) = previous
            && let Some(tail) = &self.tail
            && previous.tail_len <= self.tail_len
            && previous
                .tail
                .as_ref()
                .is_some_and(|old| Arc::ptr_eq(old, tail))
        {
            output.truncate(previous.len);
            let text = tail.text.lock().expect("argument block lock");
            output.push_str(&text[previous.tail_len..self.tail_len]);
            output.push_str(suffix);
            return previous.len;
        }
        output.clear();
        output.reserve(self.len + suffix.len());
        if let Some(tail) = self.tail.as_deref() {
            let mut blocks = Vec::with_capacity(self.len / BLOCK_BYTES);
            let mut previous = tail.previous.as_deref();
            while let Some(block) = previous {
                blocks.push(block);
                previous = block.previous.as_deref();
            }
            for block in blocks.into_iter().rev() {
                output.push_str(&block.text.lock().expect("argument block lock"));
            }
            // The tail can grow after capture. Copy only its recorded prefix.
            let text = tail.text.lock().expect("argument block lock");
            output.push_str(&text[..self.tail_len]);
        }
        output.push_str(suffix);
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshots_keep_their_utf8_prefix_when_a_block_ends_early() {
        for remaining in 1..=3 {
            let mut draft = DraftText::default();
            let head = "a".repeat(BLOCK_BYTES - remaining);
            draft.append(&head);
            let first = draft.prefix();
            draft.append("😀");
            let second = draft.prefix();
            draft.append("é");
            let third = draft.prefix();
            let next_block = "界".repeat(BLOCK_BYTES);
            draft.append(&next_block);
            let last = draft.prefix();
            drop(draft);

            let mut preview = last.materialize();
            assert_eq!(preview, format!("{head}😀é{next_block}"));
            for (prefix, expected) in [
                (third, format!("{head}😀é}}")),
                (second, format!("{head}😀}}")),
                (first, format!("{head}}}")),
            ] {
                prefix.materialize_into("}", &mut preview);
                assert_eq!(preview, expected);
            }
        }
    }
}
