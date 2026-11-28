//! A small Server-Sent Events decoder. It works on bytes and only decodes whole
//! lines, so a UTF-8 character split between two network reads stays intact.

/// Bound on one unfinished line or event, so a broken server cannot exhaust
/// memory. Real chunks are far smaller.
const MAX_PENDING: usize = 16 * 1024 * 1024;

#[derive(Debug, PartialEq)]
pub(crate) struct SseEvent {
    pub event: Option<String>,
    pub data: String,
}

#[derive(Default)]
pub(crate) struct SseDecoder {
    line: Vec<u8>,
    data: String,
    has_data: bool,
    event: Option<String>,
    /// The previous byte was `\r`; a following `\n` belongs to the same break.
    after_cr: bool,
}

impl SseDecoder {
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<SseEvent>, String> {
        let mut events = Vec::new();
        let mut rest = bytes;
        while !rest.is_empty() {
            if std::mem::take(&mut self.after_cr) && rest[0] == b'\n' {
                rest = &rest[1..];
                continue;
            }
            let Some(end) = rest.iter().position(|&b| b == b'\n' || b == b'\r') else {
                self.line.extend_from_slice(rest);
                break;
            };
            self.line.extend_from_slice(&rest[..end]);
            self.after_cr = rest[end] == b'\r';
            rest = &rest[end + 1..];
            self.end_line(&mut events);
        }
        if self.line.len() + self.data.len() > MAX_PENDING {
            return Err("stream event is too large".into());
        }
        Ok(events)
    }

    /// What is left when the connection closes without a final blank line.
    pub fn finish(&mut self) -> Vec<SseEvent> {
        let mut events = Vec::new();
        if !self.line.is_empty() {
            self.end_line(&mut events);
        }
        self.dispatch(&mut events);
        events
    }

    fn end_line(&mut self, events: &mut Vec<SseEvent>) {
        let bytes = std::mem::take(&mut self.line);
        if bytes.is_empty() {
            self.dispatch(events);
            return;
        }
        let line = String::from_utf8_lossy(&bytes);
        // A line starting with ':' is a comment (keep-alive).
        if line.starts_with(':') {
            return;
        }
        let (field, value) = match line.split_once(':') {
            Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
            None => (line.as_ref(), ""),
        };
        match field {
            "data" => {
                if self.has_data {
                    self.data.push('\n');
                }
                self.data.push_str(value);
                self.has_data = true;
            }
            "event" => self.event = Some(value.to_owned()),
            _ => {}
        }
    }

    fn dispatch(&mut self, events: &mut Vec<SseEvent>) {
        let event = self.event.take();
        if std::mem::take(&mut self.has_data) {
            events.push(SseEvent {
                event,
                data: std::mem::take(&mut self.data),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(events: &[SseEvent]) -> Vec<&str> {
        events.iter().map(|e| e.data.as_str()).collect()
    }

    #[test]
    fn handles_any_split_point_and_line_ending() {
        let text = ": ping\r\ndata: 日本語\r\n\r\nevent: error\rdata:a\rdata: b\r\rdata: [DONE]\n\n";
        let bytes = text.as_bytes();
        for split in 0..=bytes.len() {
            let mut decoder = SseDecoder::default();
            let mut events = decoder.push(&bytes[..split]).unwrap();
            events.extend(decoder.push(&bytes[split..]).unwrap());
            events.extend(decoder.finish());
            assert_eq!(data(&events), ["日本語", "a\nb", "[DONE]"], "split at {split}");
            assert_eq!(events[1].event.as_deref(), Some("error"));
            assert_eq!(events[2].event, None);
        }
    }

    #[test]
    fn keeps_an_unterminated_last_event() {
        let mut decoder = SseDecoder::default();
        assert!(decoder.push(b"data: tail").unwrap().is_empty());
        assert_eq!(data(&decoder.finish()), ["tail"]);
    }
}
