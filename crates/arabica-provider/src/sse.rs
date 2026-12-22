use super::ProviderError;

/// Consume events in wire order. A true callback result marks a terminal event.
/// Only callers recording raw exchanges need a second copy of the stream.
pub(super) async fn read_events(
    response: &mut reqwest::Response,
    provider: &str,
    mut capture: Option<&mut Vec<u8>>,
    mut handle: impl FnMut(&[u8]) -> Result<bool, ProviderError>,
) -> Result<usize, ProviderError> {
    let mut buffer = EventBuffer::default();
    let mut received = 0usize;
    let mut finished = false;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| ProviderError::new(format!("{provider} stream failed: {error}")))?
    {
        received = received.saturating_add(chunk.len());
        if let Some(raw) = &mut capture {
            raw.extend_from_slice(&chunk);
        }
        // Preserve the full response when tracing, even if a terminal
        // marker precedes the last transport chunk.
        if finished {
            continue;
        }
        buffer.push(&chunk);
        while let Some(event) = buffer.next_event() {
            if handle(event)? {
                if capture.is_none() {
                    return Ok(received);
                }
                finished = true;
                break;
            }
        }
    }
    if !finished && !buffer.remaining().is_empty() {
        handle(buffer.remaining())?;
    }
    Ok(received)
}

/// Retain only the unfinished event across chunks. Scan each byte once,
/// including delimiters that cross chunk boundaries.
#[derive(Default)]
struct EventBuffer {
    bytes: Vec<u8>,
    start: usize,
    scanned: usize,
}

impl EventBuffer {
    fn push(&mut self, chunk: &[u8]) {
        if self.start != 0 {
            self.bytes.drain(..self.start);
            self.scanned -= self.start;
            self.start = 0;
        }
        self.bytes.extend_from_slice(chunk);
    }

    fn remaining(&self) -> &[u8] {
        &self.bytes[self.start..]
    }

    fn next_event(&mut self) -> Option<&[u8]> {
        while self.scanned < self.bytes.len() {
            self.scanned += 1;
            if self.bytes[self.scanned - 1] != b'\n' {
                continue;
            }
            let frame = &self.bytes[self.start..self.scanned];
            let line = frame
                .strip_suffix(b"\r\n")
                .unwrap_or(&frame[..frame.len() - 1]);
            if let Some(event) = line
                .strip_suffix(b"\r\n")
                .or_else(|| line.strip_suffix(b"\n"))
            {
                self.start = self.scanned;
                return Some(event);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_event_order_across_line_endings_and_chunk_splits() {
        for delimiter in ["\r\n\r\n", "\n\n", "\r\n\n", "\n\r\n"] {
            let frame = format!("data: café{delimiter}data: b\n\ndata: tail");
            for width in 1..=frame.len() {
                let mut buffer = EventBuffer::default();
                let mut events = Vec::new();
                for chunk in frame.as_bytes().chunks(width) {
                    buffer.push(chunk);
                    while let Some(event) = buffer.next_event() {
                        events.push(std::str::from_utf8(event).unwrap().to_owned());
                    }
                }
                assert_eq!(events, ["data: café", "data: b"]);
                assert_eq!(buffer.remaining(), b"data: tail");
            }
        }
    }
}
