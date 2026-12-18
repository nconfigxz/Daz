//! Incremental Server-Sent Events parser.
//!
//! Providers stream with chunk boundaries that can split anywhere — between
//! lines, inside a field, mid-CRLF. The parser buffers and emits complete
//! events as soon as a blank line terminates them.

#[derive(Debug, Clone, PartialEq)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
}

#[derive(Debug, Default)]
pub struct SseParser {
    buf: String,
}

impl SseParser {
    pub fn new() -> Self {
        SseParser::default()
    }

    /// Feed a raw chunk; returns every event completed by this chunk.
    pub fn feed(&mut self, chunk: &str) -> Vec<SseEvent> {
        // Normalize CRLF so "\r\n\r\n" terminates the same way as "\n\n".
        let normalized = chunk.replace("\r\n", "\n");
        self.buf.push_str(&normalized);
        let mut out = Vec::new();
        while let Some(end) = self.buf.find("\n\n") {
            let block: String = self.buf.drain(..end + 2).collect();
            if let Some(ev) = parse_block(&block) {
                out.push(ev);
            }
        }
        out
    }

    /// Flush a trailing block that ended without a blank line (EOF).
    pub fn finish(&mut self) -> Vec<SseEvent> {
        if self.buf.trim().is_empty() {
            return Vec::new();
        }
        let block = std::mem::take(&mut self.buf);
        parse_block(&block).into_iter().collect()
    }
}

fn parse_block(block: &str) -> Option<SseEvent> {
    let mut event: Option<String> = None;
    let mut data_lines: Vec<&str> = Vec::new();
    for line in block.lines() {
        if line.is_empty() || line.starts_with(':') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("event:") {
            event = Some(rest.trim_start().to_string());
        } else if let Some(rest) = line.strip_prefix("data:") {
            data_lines.push(rest.strip_prefix(' ').unwrap_or(rest));
        }
        // other fields (id:, retry:) intentionally ignored
    }
    if data_lines.is_empty() && event.is_none() {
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

    fn datas(events: &[SseEvent]) -> Vec<String> {
        events.iter().map(|e| e.data.clone()).collect()
    }

    #[test]
    fn single_event_per_blank_line() {
        let mut p = SseParser::new();
        let out = p.feed("data: hello\n\n");
        assert_eq!(datas(&out), vec!["hello".to_string()]);
    }

    #[test]
    fn splits_across_chunks() {
        let mut p = SseParser::new();
        assert!(p.feed("data: he").is_empty());
        let out = p.feed("llo\n\ndata: two\n\n");
        assert_eq!(datas(&out), vec!["hello".to_string(), "two".to_string()]);
    }

    #[test]
    fn handles_crlf_and_event_field() {
        let mut p = SseParser::new();
        let out = p.feed("event: content_block_delta\r\ndata: {\"x\":1}\r\n\r\n");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].event.as_deref(), Some("content_block_delta"));
        assert_eq!(out[0].data, "{\"x\":1}");
    }

    #[test]
    fn multiline_data_joins_and_comments_ignored() {
        let mut p = SseParser::new();
        let out = p.feed(": keep-alive comment\ndata: line1\ndata:line2\n\n");
        assert_eq!(datas(&out), vec!["line1\nline2".to_string()]);
    }

    #[test]
    fn done_sentinel_passes_through() {
        let mut p = SseParser::new();
        let out = p.feed("data: [DONE]\n\n");
        assert_eq!(datas(&out), vec!["[DONE]".to_string()]);
    }

    #[test]
    fn finish_flushes_trailing_block() {
        let mut p = SseParser::new();
        assert!(p.feed("data: tail").is_empty());
        let out = p.finish();
        assert_eq!(datas(&out), vec!["tail".to_string()]);
    }
}
