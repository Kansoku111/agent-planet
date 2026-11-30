//! Output decoding and the bounded buffer behind `CommandResult::output`.

/// Decodes a byte stream as UTF-8 without splitting characters at chunk
/// boundaries. Invalid bytes become U+FFFD.
#[derive(Default)]
pub(crate) struct Utf8Decoder {
    pending: Vec<u8>,
}

impl Utf8Decoder {
    pub(crate) fn push(&mut self, chunk: &[u8]) -> String {
        self.pending.extend_from_slice(chunk);
        let mut out = String::new();
        let mut start = 0;
        loop {
            match std::str::from_utf8(&self.pending[start..]) {
                Ok(valid) => {
                    out.push_str(valid);
                    start = self.pending.len();
                    break;
                }
                Err(error) => {
                    let valid = error.valid_up_to();
                    out.push_str(&String::from_utf8_lossy(
                        &self.pending[start..start + valid],
                    ));
                    start += valid;
                    match error.error_len() {
                        Some(bad) => {
                            out.push('\u{FFFD}');
                            start += bad;
                        }
                        // An incomplete character: wait for the rest.
                        None => break,
                    }
                }
            }
        }
        self.pending.drain(..start);
        out
    }

    pub(crate) fn finish(&mut self) -> String {
        let rest = std::mem::take(&mut self.pending);
        String::from_utf8_lossy(&rest).into_owned()
    }
}

/// Keeps the last `cap` bytes, like the old app's shell executor: the end of
/// the output is where errors and summaries are.
pub(crate) struct TailBuffer {
    cap: usize,
    text: String,
    dropped: bool,
}

impl TailBuffer {
    pub(crate) fn new(cap: usize) -> Self {
        Self {
            cap,
            text: String::new(),
            dropped: false,
        }
    }

    pub(crate) fn push(&mut self, chunk: &str) {
        self.text.push_str(chunk);
        // Trim lazily so a chatty command does not shift the buffer on every read.
        if self.text.len() > self.cap.saturating_mul(2) {
            self.trim();
        }
    }

    fn trim(&mut self) {
        if self.text.len() <= self.cap {
            return;
        }
        let mut cut = self.text.len() - self.cap;
        while !self.text.is_char_boundary(cut) {
            cut += 1;
        }
        self.text.drain(..cut);
        self.dropped = true;
    }

    /// Returns the retained text and whether anything was dropped.
    pub(crate) fn finish(mut self) -> (String, bool) {
        self.trim();
        (self.text, self.dropped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoder_joins_split_characters() {
        let bytes = "あい".as_bytes();
        let mut decoder = Utf8Decoder::default();
        let mut out = String::new();
        for byte in bytes {
            out.push_str(&decoder.push(std::slice::from_ref(byte)));
        }
        out.push_str(&decoder.finish());
        assert_eq!(out, "あい");
    }

    #[test]
    fn decoder_replaces_invalid_bytes_and_continues() {
        let mut decoder = Utf8Decoder::default();
        assert_eq!(decoder.push(b"a\xffb"), "a\u{FFFD}b");
        // A truncated character at the end of the stream is not lost silently.
        assert_eq!(decoder.push(&[0xE3, 0x81]), "");
        assert_eq!(decoder.finish(), "\u{FFFD}");
    }

    #[test]
    fn tail_buffer_keeps_the_end_on_a_char_boundary() {
        let mut buffer = TailBuffer::new(7);
        for _ in 0..10 {
            buffer.push("あい");
        }
        let (text, truncated) = buffer.finish();
        assert!(truncated);
        assert_eq!(text, "あい");
    }

    #[test]
    fn tail_buffer_within_cap_is_not_truncated() {
        let mut buffer = TailBuffer::new(16);
        buffer.push("hello");
        assert_eq!(buffer.finish(), ("hello".to_string(), false));
    }
}
