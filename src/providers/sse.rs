use futures_util::Stream;
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
}

pub struct SseDecoder {
    buf: Vec<u8>,
    event: Option<String>,
    data: Vec<String>,
    bom_checked: bool,
}

impl Default for SseDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl SseDecoder {
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            event: None,
            data: Vec::new(),
            bom_checked: false,
        }
    }

    pub fn push(&mut self, bytes: &[u8]) -> Vec<SseEvent> {
        let mut bytes = bytes;
        if !self.bom_checked {
            self.bom_checked = true;
            if bytes.starts_with(b"\xef\xbb\xbf") {
                bytes = &bytes[3..];
            }
        }
        self.buf.extend_from_slice(bytes);
        let mut events = Vec::new();
        while let Some(pos) = self.buf.iter().position(|b| *b == b'\n') {
            let mut line = self.buf.drain(..=pos).collect::<Vec<_>>();
            if line.ends_with(b"\n") {
                line.pop();
            }
            if line.ends_with(b"\r") {
                line.pop();
            }
            self.handle_line(&String::from_utf8_lossy(&line), &mut events);
        }
        events
    }

    pub fn finish(&mut self) -> Vec<SseEvent> {
        let mut events = Vec::new();
        if !self.buf.is_empty() {
            let line = String::from_utf8_lossy(&self.buf).to_string();
            self.buf.clear();
            self.handle_line(&line, &mut events);
        }
        self.flush(&mut events);
        events
    }

    fn handle_line(&mut self, line: &str, events: &mut Vec<SseEvent>) {
        if line.is_empty() {
            self.flush(events);
            return;
        }
        if line.starts_with(':') {
            return;
        }
        let (field, mut value) = line.split_once(':').unwrap_or((line, ""));
        if let Some(rest) = value.strip_prefix(' ') {
            value = rest;
        }
        match field {
            "event" => self.event = Some(value.to_string()),
            "data" => self.data.push(value.to_string()),
            _ => {}
        }
    }

    fn flush(&mut self, events: &mut Vec<SseEvent>) {
        if !self.data.is_empty() {
            events.push(SseEvent {
                event: self.event.take(),
                data: self.data.join("\n"),
            });
            self.data.clear();
        } else {
            self.event = None;
        }
    }
}

pub async fn collect_sse<S, E>(
    mut stream: S,
    mut on_event: impl FnMut(SseEvent) -> Result<(), E>,
) -> Result<(), E>
where
    S: Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Unpin,
    E: From<reqwest::Error>,
{
    use futures_util::StreamExt;
    let mut dec = SseDecoder::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        for ev in dec.push(&chunk) {
            on_event(ev)?;
        }
    }
    for ev in dec.finish() {
        on_event(ev)?;
    }
    Ok(())
}

pub fn json_event_data(ev: &SseEvent) -> Option<Value> {
    if ev.data.trim() == "[DONE]" {
        return None;
    }
    serde_json::from_str(&ev.data).ok()
}

pub fn is_event_stream(content_type: Option<&str>) -> bool {
    content_type
        .map(|v| {
            v.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case("text/event-stream")
        })
        .unwrap_or(false)
}
