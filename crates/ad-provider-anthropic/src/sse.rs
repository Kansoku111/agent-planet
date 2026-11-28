//! Server-sent events, fed with network chunks of any size.

#[derive(Debug, Default, PartialEq)]
pub(crate) struct SseEvent {
    /// The `event:` field; empty when the server sent none.
    pub event: String,
    pub data: String,
}

#[derive(Default)]
pub(crate) struct SseParser {
    // Bytes, not text: a chunk may end inside a multi-byte character, and line
    // breaks never occur inside one.
    line: Vec<u8>,
    /// The last line ended with CR, so a following LF belongs to it.
    after_cr: bool,
    event: String,
    data: Vec<String>,
}

impl SseParser {
    pub fn push(&mut self, chunk: &[u8]) -> Vec<SseEvent> {
        let mut events = Vec::new();
        for &byte in chunk {
            let after_cr = std::mem::replace(&mut self.after_cr, byte == b'\r');
            match byte {
                b'\n' if after_cr => {}
                b'\n' | b'\r' => self.end_line(&mut events),
                _ => self.line.push(byte),
            }
        }
        events
    }

    /// Flushes an event that the end of the body left unterminated.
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
        let (field, value) = line.split_once(':').unwrap_or((&line, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "event" => self.event = value.to_string(),
            "data" => self.data.push(value.to_string()),
            // Comments (empty field name) and unused fields.
            _ => {}
        }
    }

    fn dispatch(&mut self, events: &mut Vec<SseEvent>) {
        let event = std::mem::take(&mut self.event);
        let data = std::mem::take(&mut self.data);
        if !event.is_empty() || !data.is_empty() {
            events.push(SseEvent {
                event,
                data: data.join("\n"),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_in_chunks(input: &[u8], size: usize) -> Vec<SseEvent> {
        let mut parser = SseParser::default();
        let mut events: Vec<SseEvent> = input.chunks(size).flat_map(|c| parser.push(c)).collect();
        events.extend(parser.finish());
        events
    }

    #[test]
    fn any_chunking_and_line_ending_give_the_same_events() {
        let expected = vec![
            SseEvent {
                event: "a".into(),
                data: "{\"t\":\"日本語🙂\"}".into(),
            },
            SseEvent {
                event: "".into(),
                data: "one\ntwo".into(),
            },
            SseEvent {
                event: "last".into(),
                data: "x".into(),
            },
        ];
        for ending in ["\n", "\r\n", "\r"] {
            let input = [
                "event: a",
                "data: {\"t\":\"日本語🙂\"}",
                "",
                ": comment",
                "data:one",
                "data: two",
                "",
                "",
                "event: last",
                "data: x",
            ]
            .join(ending);
            for size in [1, 2, 3, 5, 7, 1000] {
                assert_eq!(
                    parse_in_chunks(input.as_bytes(), size),
                    expected,
                    "ending {ending:?} size {size}"
                );
            }
        }
    }
}
