//! Server-sent events: only the `data:` lines matter, since every Responses
//! event names its type inside the JSON.

/// One event larger than this is not a Responses event.
const MAX_EVENT_BYTES: usize = 64 * 1024 * 1024;

#[derive(Default)]
pub(crate) struct SseDecoder {
    /// The unfinished line. Kept as bytes: a chunk may end inside a character.
    line: Vec<u8>,
    data: Vec<String>,
    size: usize,
}

impl SseDecoder {
    /// Feeds a chunk and returns the data of the events it completed, or
    /// `None` when an event grew past any plausible size.
    pub fn feed(&mut self, mut chunk: &[u8]) -> Option<Vec<String>> {
        let mut events = Vec::new();
        while let Some(end) = chunk.iter().position(|&b| b == b'\n') {
            self.line.extend_from_slice(&chunk[..end]);
            chunk = &chunk[end + 1..];
            self.end_line(&mut events);
        }
        self.line.extend_from_slice(chunk);
        (self.line.len() + self.size <= MAX_EVENT_BYTES).then_some(events)
    }

    /// The event left over when the stream ends without a blank line.
    pub fn finish(&mut self) -> Vec<String> {
        let mut events = Vec::new();
        if !self.line.is_empty() {
            self.end_line(&mut events);
        }
        self.end_line(&mut events);
        events
    }

    fn end_line(&mut self, events: &mut Vec<String>) {
        if self.line.last() == Some(&b'\r') {
            self.line.pop();
        }
        if self.line.is_empty() {
            if !self.data.is_empty() {
                events.push(self.data.join("\n"));
                self.data.clear();
                self.size = 0;
            }
            return;
        }
        if let Some(value) = self.line.strip_prefix(b"data:") {
            let value = String::from_utf8_lossy(value).trim_start().to_owned();
            self.size += value.len();
            self.data.push(value);
        }
        self.line.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_survive_any_chunking() {
        let stream =
            "event: a\r\ndata: {\"t\":\"あい\"}\r\n\r\n: ping\n\ndata: one\ndata:two\n\ndata: last";
        for size in 1..12 {
            let mut decoder = SseDecoder::default();
            let mut events: Vec<String> = stream
                .as_bytes()
                .chunks(size)
                .flat_map(|c| decoder.feed(c).unwrap())
                .collect();
            events.extend(decoder.finish());
            assert_eq!(
                events,
                ["{\"t\":\"あい\"}", "one\ntwo", "last"],
                "chunk size {size}"
            );
        }
    }
}
