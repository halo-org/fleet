//! Server-sent events, decoded as the HTML standard describes.

/// Decodes the data of server-sent events from a byte stream.
///
/// Comments and fields other than `data` are ignored, and an event left incomplete when the
/// stream ends is discarded.
#[derive(Default)]
pub struct Decoder {
    line: Vec<u8>,
    data: Option<String>,
    after_cr: bool,
    started: bool,
}

impl Decoder {
    /// Decodes the next chunk of the stream and returns the data of the events it completes.
    pub fn decode(&mut self, chunk: &[u8]) -> Vec<String> {
        let mut events = Vec::new();
        for &byte in chunk {
            let after_cr = core::mem::take(&mut self.after_cr);
            match byte {
                b'\n' if after_cr => {}
                b'\r' | b'\n' => {
                    self.after_cr = byte == b'\r';
                    let line = core::mem::take(&mut self.line);
                    events.extend(self.line(&line));
                }
                _ => self.line.push(byte),
            }
        }
        events
    }

    fn line(&mut self, line: &[u8]) -> Option<String> {
        let line = if core::mem::replace(&mut self.started, true) {
            line
        } else {
            line.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(line)
        };
        if line.is_empty() {
            return self.data.take();
        }
        let (field, value) = match line.iter().position(|&byte| byte == b':') {
            Some(0) => return None,
            Some(colon) => {
                let (field, value) = line.split_at(colon);
                let value = value.get(1..).unwrap_or_default();
                (field, value.strip_prefix(b" ").unwrap_or(value))
            }
            None => (line, &[][..]),
        };
        if field == b"data" {
            let value = String::from_utf8_lossy(value);
            match &mut self.data {
                Some(data) => {
                    data.push('\n');
                    data.push_str(&value);
                }
                None => self.data = Some(value.into_owned()),
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(chunks: &[&[u8]]) -> Vec<String> {
        let mut decoder = Decoder::default();
        chunks
            .iter()
            .flat_map(|chunk| decoder.decode(chunk))
            .collect()
    }

    #[test]
    fn events_end_at_blank_lines() {
        let stream = b"\xEF\xBB\xBF: keep-alive\n\nevent: message\nid: 1\ndata: {\"a\":1}\n\ndata:{}\r\n\r\n";

        assert_eq!(decode(&[stream]), [r#"{"a":1}"#, "{}"]);
    }

    #[test]
    fn data_lines_join_with_newlines() {
        let stream = b"data: {\ndata:  \"a\": 1\ndata\ndata: }\n\n";

        assert_eq!(decode(&[stream]), ["{\n \"a\": 1\n\n}"]);
    }

    #[test]
    fn lines_may_span_chunks_and_end_with_any_line_break() {
        let chunks: [&[u8]; 6] = [
            b"da",
            b"ta: 1\r",
            b"\n\r",
            b"\ndata: 2\r\r",
            b"data: 3\n",
            b"\n",
        ];

        assert_eq!(decode(&chunks), ["1", "2", "3"]);
    }

    #[test]
    fn incomplete_events_are_discarded() {
        assert_eq!(
            decode(&[b": comment\n\n", b"data: {}\n"]),
            Vec::<String>::new()
        );
    }
}
