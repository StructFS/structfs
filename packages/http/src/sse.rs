//! Provider-independent, incremental UTF-8 event framing.
//!
//! The byte ceiling covers the entire event, including comments and ignored
//! fields. CRLF, LF and CR delimit lines. A blank line dispatches data; EOF
//! discards an unfinished event (one without its trailing blank line), per
//! the WHATWG algorithm, so a truncated event is never dispatched. Empty
//! data fields count. Errors are terminal. Frames completed before an error
//! remain in output order. A UTF-8 byte order mark at the very start of the
//! stream is skipped, per the WHATWG algorithm; anywhere else it is data.

/// The UTF-8 byte order mark.
const BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];

/// One dispatched server-sent event.
///
/// Construct with [`SseFrame::new`] and the `with_*` builders; the struct is
/// `#[non_exhaustive]` so new SSE fields can be added without a breaking
/// change.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct SseFrame {
    /// The `data` field, with multiple `data:` lines joined by newlines.
    pub data: String,

    /// The `event` field, if this event carried one.
    pub event: Option<String>,

    /// The last event ID *in effect* for this event.
    ///
    /// Per the SSE specification the last-event-ID buffer persists across
    /// dispatches: once an `id:` line is seen, every later event carries it
    /// until another `id:` replaces it. It is not consumed by a dispatch.
    pub id: Option<String>,

    /// A new reconnection time (milliseconds), when one was read since the
    /// previous dispatched frame.
    ///
    /// Per the WHATWG algorithm `retry:` takes effect when the field is
    /// *read*, not when an event dispatches — so a block holding only
    /// `retry:` (no data) is not lost: the value is carried to the next
    /// frame here, and is also available immediately, and persistently, from
    /// [`SseFramer::reconnection_time`]. This field is `None` on frames
    /// that did not change it.
    pub retry: Option<u64>,
}

impl SseFrame {
    /// A frame carrying only data.
    pub fn new(data: impl Into<String>) -> Self {
        Self {
            data: data.into(),
            ..Default::default()
        }
    }

    /// Set the event type.
    #[must_use]
    pub fn with_event(mut self, event: impl Into<String>) -> Self {
        self.event = Some(event.into());
        self
    }

    /// Set the last event ID in effect.
    #[must_use]
    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }

    /// Set the reconnection time in milliseconds.
    #[must_use]
    pub fn with_retry(mut self, retry: u64) -> Self {
        self.retry = Some(retry);
        self
    }
}

/// A terminal framing failure. Nothing is emitted after one.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum SseError {
    /// One event exceeded the configured byte ceiling.
    #[error("SSE frame exceeds the configured byte limit")]
    FrameTooLarge,

    /// A line was not valid UTF-8.
    #[error("SSE stream contains invalid UTF-8")]
    InvalidUtf8,
}

/// Incremental SSE framer: push bytes, take whole frames.
pub struct SseFramer {
    limit: usize,
    size: usize,
    line: Vec<u8>,
    data: Vec<String>,
    event: Option<String>,
    /// The last-event-ID buffer; never reset by a dispatch.
    id: Option<String>,
    /// A reconnection time read since the last dispatched frame.
    pending_retry: Option<u64>,
    /// The reconnection time currently in effect.
    reconnection_time: Option<u64>,
    skip_lf: bool,
    ended: bool,
    /// How many leading bytes matched [`BOM`] so far, while the stream
    /// start is still undecided; `None` once it is.
    bom_matched: Option<usize>,
}

impl SseFramer {
    /// A framer that rejects any single event larger than `max_frame_bytes`.
    pub fn new(max_frame_bytes: usize) -> Self {
        Self {
            limit: max_frame_bytes,
            size: 0,
            line: Vec::new(),
            data: Vec::new(),
            event: None,
            id: None,
            pending_retry: None,
            reconnection_time: None,
            skip_lf: false,
            ended: false,
            bom_matched: Some(0),
        }
    }

    /// The reconnection time in effect, in milliseconds: the last valid
    /// `retry:` value read, whether or not any event has dispatched since.
    pub fn reconnection_time(&self) -> Option<u64> {
        self.reconnection_time
    }

    /// The last-event-ID buffer: what a client would send as
    /// `Last-Event-ID` when reconnecting. An empty `id:` line sets it to
    /// the empty string.
    pub fn last_event_id(&self) -> Option<&str> {
        self.id.as_deref()
    }

    /// Feed a chunk of bytes, returning every frame it completed.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<Result<SseFrame, SseError>> {
        let mut output = Vec::new();
        for &byte in bytes {
            if self.ended {
                break;
            }
            if let Some(matched) = self.bom_matched {
                if byte == BOM[matched] {
                    // Possibly a BOM, possibly split across chunks.
                    self.bom_matched = (matched + 1 < BOM.len()).then_some(matched + 1);
                    continue;
                }
                // Not a BOM after all: what matched so far is stream data.
                self.bom_matched = None;
                for &held in &BOM[..matched] {
                    self.push_byte(held, &mut output);
                }
            }
            self.push_byte(byte, &mut output);
        }
        output
    }

    /// Frame one byte of the stream (after any leading BOM).
    fn push_byte(&mut self, byte: u8, output: &mut Vec<Result<SseFrame, SseError>>) {
        if self.ended {
            return;
        }
        if self.skip_lf {
            self.skip_lf = false;
            if byte == b'\n' {
                return;
            }
        }
        if self.size == self.limit {
            self.ended = true;
            self.line.clear();
            self.data.clear();
            output.push(Err(SseError::FrameTooLarge));
            return;
        }
        self.size += 1;
        if byte == b'\r' || byte == b'\n' {
            self.skip_lf = byte == b'\r';
            match self.end_line() {
                Ok(Some(frame)) => output.push(Ok(frame)),
                Ok(None) => (),
                Err(error) => {
                    self.ended = true;
                    output.push(Err(error));
                }
            }
        } else {
            self.line.push(byte);
        }
    }

    /// Signal end of stream. Per the WHATWG algorithm, pending data is
    /// discarded: an event the stream ended inside (before its blank line)
    /// is never dispatched, so a dropped connection cannot pass a truncated
    /// event off as a whole one. Ending the stream produces no frames.
    pub fn finish(&mut self) -> Vec<Result<SseFrame, SseError>> {
        self.ended = true;
        self.bom_matched = None;
        self.line.clear();
        self.data.clear();
        self.event = None;
        Vec::new()
    }

    fn end_line(&mut self) -> Result<Option<SseFrame>, SseError> {
        let bytes = std::mem::take(&mut self.line);
        let line = std::str::from_utf8(&bytes).map_err(|_| SseError::InvalidUtf8)?;
        if line.is_empty() {
            return Ok(self.dispatch());
        }

        let (field, value) = line.split_once(':').unwrap_or((line, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);

        match field {
            "data" => self.data.push(value.to_owned()),
            "event" => self.event = Some(value.to_owned()),
            "id" if !value.contains('\0') => self.id = Some(value.to_owned()),
            "retry" if !value.is_empty() && value.bytes().all(|c| c.is_ascii_digit()) => {
                // Takes effect immediately, independent of dispatch.
                if let Ok(ms) = value.parse() {
                    self.reconnection_time = Some(ms);
                    self.pending_retry = Some(ms);
                }
            }
            _ => (),
        }

        Ok(None)
    }

    fn dispatch(&mut self) -> Option<SseFrame> {
        self.size = 0;
        let data = std::mem::take(&mut self.data);
        let event = self.event.take();

        if data.is_empty() {
            // Per the specification the data and event-type buffers reset
            // even when no event fires; the last-event-ID buffer does not,
            // and a reconnection time already took effect when it was read
            // — keep it pending for the next frame.
            return None;
        }

        let retry = self.pending_retry.take();

        Some(SseFrame {
            data: data.join("\n"),
            event,
            // The last event ID persists across dispatches: it is the value
            // a client would send as `Last-Event-ID` when reconnecting.
            id: self.id.clone(),
            retry,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_event_id_persists_across_frames() {
        let mut framer = SseFramer::new(256);
        let mut frames = framer.push(b"id: 1\ndata: a\n\ndata: b\n\n");
        frames.extend(framer.push(b"id: 2\ndata: c\n\ndata: d\n\n"));

        let ids: Vec<Option<&str>> = frames
            .iter()
            .map(|f| f.as_ref().unwrap().id.as_deref())
            .collect();
        assert_eq!(ids, vec![Some("1"), Some("1"), Some("2"), Some("2")]);
    }

    #[test]
    fn an_event_with_no_data_does_not_clear_the_last_event_id() {
        let mut framer = SseFramer::new(256);
        // A lone `id:` with no data dispatches nothing, but is remembered.
        assert!(framer.push(b"id: 7\n\n").is_empty());
        let frames = framer.push(b"data: later\n\n");
        assert_eq!(frames[0].as_ref().unwrap().id.as_deref(), Some("7"));
    }

    #[test]
    fn a_retry_only_block_is_not_lost() {
        let mut framer = SseFramer::new(256);
        // No data: nothing dispatches, but the retry takes effect at once.
        assert!(framer.push(b"retry: 3000\n\n").is_empty());
        assert_eq!(framer.reconnection_time(), Some(3000));

        // ... and is surfaced on the next frame, once.
        let frames = framer.push(b"data: a\n\ndata: b\n\n");
        assert_eq!(frames[0].as_ref().unwrap().retry, Some(3000));
        assert_eq!(frames[1].as_ref().unwrap().retry, None);
        // The value in effect persists.
        assert_eq!(framer.reconnection_time(), Some(3000));
    }

    #[test]
    fn an_empty_id_resets_the_last_event_id_to_empty() {
        let mut framer = SseFramer::new(256);
        let mut frames = framer.push(b"id: 5\ndata: a\n\n");
        frames.extend(framer.push(b"id\ndata: b\n\n"));
        frames.extend(framer.push(b"id:\ndata: c\n\n"));

        let ids: Vec<Option<&str>> = frames
            .iter()
            .map(|f| f.as_ref().unwrap().id.as_deref())
            .collect();
        assert_eq!(ids, vec![Some("5"), Some(""), Some("")]);
        assert_eq!(framer.last_event_id(), Some(""));
    }

    fn data_of(frames: Vec<Result<SseFrame, SseError>>) -> Vec<String> {
        frames.into_iter().map(|f| f.unwrap().data).collect()
    }

    #[test]
    fn a_leading_bom_is_skipped() {
        let mut framer = SseFramer::new(256);
        let frames = framer.push(b"\xEF\xBB\xBFdata: a\n\n");
        assert_eq!(data_of(frames), vec!["a"]);
    }

    #[test]
    fn a_leading_bom_split_across_chunks_is_skipped() {
        let mut framer = SseFramer::new(256);
        assert!(framer.push(b"\xEF").is_empty());
        assert!(framer.push(b"\xBB").is_empty());
        let frames = framer.push(b"\xBFdata: a\n\n");
        assert_eq!(data_of(frames), vec!["a"]);
    }

    #[test]
    fn only_the_first_bom_is_skipped() {
        // A second BOM is part of the first line's field name, so the line
        // is not `data` and is ignored, per the specification.
        let mut framer = SseFramer::new(256);
        let frames = framer.push(b"\xEF\xBB\xBF\xEF\xBB\xBFdata: a\n\ndata: b\n\n");
        assert_eq!(data_of(frames), vec!["b"]);

        // Later in the stream it is ordinary data.
        let mut framer = SseFramer::new(256);
        let frames = framer.push("data: x\n\ndata: \u{feff}y\n\n".as_bytes());
        assert_eq!(data_of(frames), vec!["x", "\u{feff}y"]);
    }

    #[test]
    fn a_partial_bom_is_stream_data() {
        // Two BOM bytes then something else: the held bytes are replayed,
        // and they are not valid UTF-8.
        let mut framer = SseFramer::new(256);
        let frames = framer.push(b"\xEF\xBBdata: a\n\n");
        assert_eq!(frames, vec![Err(SseError::InvalidUtf8)]);

        // A stream that ends partway into a BOM ends inside an unfinished
        // line, which is discarded.
        let mut framer = SseFramer::new(256);
        assert!(framer.push(b"\xEF").is_empty());
        assert!(framer.finish().is_empty());

        // A BOM-only stream is empty.
        let mut framer = SseFramer::new(256);
        assert!(framer.push(&BOM).is_empty());
        assert!(framer.finish().is_empty());
    }

    #[test]
    fn an_event_the_stream_ends_inside_is_discarded() {
        // WHATWG: "If the file ends in the middle of an event, before the
        // final empty line, the incomplete event is not dispatched."
        for tail in [
            &b"data: {\"a\":"[..],
            b"data: whole line\n",
            b"data: a\nevent: x\n",
        ] {
            let mut framer = SseFramer::new(256);
            let mut frames = framer.push(b"data: done\n\n");
            frames.extend(framer.push(tail));
            frames.extend(framer.finish());
            assert_eq!(data_of(frames), vec!["done"], "{tail:?}");
            // The stream is over: nothing more is framed.
            assert!(framer.push(b"\n\ndata: late\n\n").is_empty());
        }
    }

    #[test]
    fn frame_builders_compose() {
        let frame = SseFrame::new("hello")
            .with_event("delta")
            .with_id("9")
            .with_retry(1500);
        assert_eq!(frame.data, "hello");
        assert_eq!(frame.event.as_deref(), Some("delta"));
        assert_eq!(frame.id.as_deref(), Some("9"));
        assert_eq!(frame.retry, Some(1500));
    }

    #[test]
    fn errors_render_as_prose_not_debug() {
        assert_eq!(
            SseError::FrameTooLarge.to_string(),
            "SSE frame exceeds the configured byte limit"
        );
        assert_eq!(
            SseError::InvalidUtf8.to_string(),
            "SSE stream contains invalid UTF-8"
        );
    }
}
