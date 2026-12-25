//! Incremental UTF-8 Server-Sent Events parser matching `src/providers/shared/sse.ts`.

use crate::error::{ProviderError, ProviderErrorKind};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SseEvent {
    pub event: String,
    pub data: String,
}

#[derive(Default)]
pub struct SseDecoder {
    utf8_tail: Vec<u8>,
    buffer: String,
    saw_first: bool,
}

impl SseDecoder {
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<SseEvent>, ProviderError> {
        let mut combined = Vec::with_capacity(self.utf8_tail.len() + bytes.len());
        combined.extend_from_slice(&self.utf8_tail);
        combined.extend_from_slice(bytes);
        self.utf8_tail.clear();

        match std::str::from_utf8(&combined) {
            Ok(valid) => self.append_text(valid),
            Err(err) => {
                let valid_up_to = err.valid_up_to();
                if valid_up_to > 0 {
                    let prefix =
                        std::str::from_utf8(&combined[..valid_up_to]).expect("valid UTF-8 prefix");
                    self.append_text(prefix);
                }
                if err.error_len().is_none() {
                    self.utf8_tail.extend_from_slice(&combined[valid_up_to..]);
                } else {
                    return Err(ProviderError::new(
                        ProviderErrorKind::StreamError,
                        "Provider stream delivered invalid UTF-8.",
                    ));
                }
            }
        }

        Ok(self.drain_complete_blocks())
    }

    pub fn finish(&mut self) -> Result<Option<SseEvent>, ProviderError> {
        if !self.utf8_tail.is_empty() {
            return Err(ProviderError::new(
                ProviderErrorKind::StreamError,
                "Provider stream ended mid UTF-8 sequence.",
            ));
        }
        let trailing = std::mem::take(&mut self.buffer);
        Ok(parse_sse_block(&trailing))
    }

    fn append_text(&mut self, text: &str) {
        if !self.saw_first {
            self.saw_first = true;
            self.buffer
                .push_str(text.strip_prefix('\u{feff}').unwrap_or(text));
        } else {
            self.buffer.push_str(text);
        }
    }

    fn drain_complete_blocks(&mut self) -> Vec<SseEvent> {
        let mut events = Vec::new();
        while let Some((end, sep_len)) = find_block_separator(&self.buffer) {
            let block = &self.buffer[..end];
            if let Some(event) = parse_sse_block(block) {
                events.push(event);
            }
            self.buffer.drain(..end + sep_len);
        }
        events
    }
}

fn find_block_separator(text: &str) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\n' && i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
            return Some((i, 2));
        }
        if bytes[i] == b'\r'
            && i + 3 < bytes.len()
            && bytes[i + 1] == b'\n'
            && bytes[i + 2] == b'\r'
            && bytes[i + 3] == b'\n'
        {
            return Some((i, 4));
        }
        if bytes[i] == b'\r'
            && i + 2 < bytes.len()
            && bytes[i + 1] == b'\n'
            && bytes[i + 2] == b'\n'
        {
            return Some((i, 3));
        }
        if bytes[i] == b'\n'
            && i + 2 < bytes.len()
            && bytes[i + 1] == b'\r'
            && bytes[i + 2] == b'\n'
        {
            return Some((i, 3));
        }
        i += 1;
    }
    None
}

fn parse_sse_block(block: &str) -> Option<SseEvent> {
    let mut event = "message".to_owned();
    let mut data_lines = Vec::new();
    for line in block.split('\n') {
        let trimmed = line.trim_end_matches('\r').trim_end();
        if let Some(name) = trimmed.strip_prefix("event:") {
            event = name.trim_start().to_owned();
        } else if let Some(data) = trimmed.strip_prefix("data:") {
            data_lines.push(data.trim_start());
        }
    }
    if data_lines.is_empty() {
        return None;
    }
    Some(SseEvent {
        event,
        data: data_lines.join("\n"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_split_utf8_and_multiline_data_blocks() {
        let mut decoder = SseDecoder::default();
        let payload = "event: content_block_delta\r\ndata: {\"text\":\"你好\"}\r\n\r\ndata: line1\ndata: line2\n\n";
        let bytes = payload.as_bytes();
        // Split right in the middle of the multi-byte Chinese character.
        let split = payload.find('你').unwrap() + 1;
        let first = decoder.push(&bytes[..split]).unwrap();
        assert!(first.is_empty());
        let second = decoder.push(&bytes[split..]).unwrap();
        assert_eq!(second.len(), 2);
        assert_eq!(second[0].event, "content_block_delta");
        assert_eq!(second[0].data, "{\"text\":\"你好\"}");
        assert_eq!(second[1].event, "message");
        assert_eq!(second[1].data, "line1\nline2");
        assert!(decoder.finish().unwrap().is_none());
    }
}
