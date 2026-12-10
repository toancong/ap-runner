//! Bedrock's `application/vnd.amazon.eventstream` framing, as the AWS SDK's
//! `DecodingEventStreamIterator` reads it for `ConverseStream`.

/// A header's value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HeaderValue {
    Bool(bool),
    Integer(i64),
    Bytes(Vec<u8>),
    String(String),
    Timestamp(i64),
    Uuid([u8; 16]),
}

/// One message of the stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Message {
    pub headers: Vec<(String, HeaderValue)>,
    pub payload: Vec<u8>,
}

impl Message {
    /// A string header, such as `:event-type`.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find_map(|(header, value)| match value {
            HeaderValue::String(value) if header == name => Some(value.as_str()),
            _ => None,
        })
    }
}

/// Reads messages from the chunks of a body as they arrive.
#[derive(Debug, Default)]
pub(crate) struct Decoder {
    buffer: Vec<u8>,
}

const PRELUDE: usize = 12;

impl Decoder {
    /// Adds a chunk of the body.
    pub fn feed(&mut self, chunk: &[u8]) {
        self.buffer.extend_from_slice(chunk);
    }

    /// The next complete message, or `None` until more of the body arrives.
    ///
    /// # Errors
    ///
    /// Fails, as the SDK's parser does, when a checksum doesn't match or a header can't be read.
    pub fn next(&mut self) -> Result<Option<Message>, String> {
        if self.buffer.len() < PRELUDE {
            return Ok(None);
        }
        let total = u32_at(&self.buffer, 0) as usize;
        let headers_length = u32_at(&self.buffer, 4) as usize;
        if crc32(&self.buffer[..8]) != u32_at(&self.buffer, 8) {
            return Err("Prelude checksum mismatch".into());
        }
        if total < PRELUDE + headers_length + 4 {
            return Err("Failed to parse message length.".into());
        }
        if self.buffer.len() < total {
            return Ok(None);
        }
        let frame: Vec<u8> = self.buffer.drain(..total).collect();
        if crc32(&frame[..total - 4]) != u32_at(&frame, total - 4) {
            return Err("Message checksum mismatch".into());
        }
        let headers = parse_headers(&frame[PRELUDE..PRELUDE + headers_length])?;
        let payload = frame[PRELUDE + headers_length..total - 4].to_vec();
        Ok(Some(Message { headers, payload }))
    }
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn parse_headers(mut bytes: &[u8]) -> Result<Vec<(String, HeaderValue)>, String> {
    let invalid = || "Failed to parse event stream headers.".to_owned();
    let take = |bytes: &mut &[u8], count: usize| -> Result<Vec<u8>, String> {
        if bytes.len() < count {
            return Err(invalid());
        }
        let (head, rest) = bytes.split_at(count);
        *bytes = rest;
        Ok(head.to_vec())
    };
    let int = |raw: &[u8]| raw.iter().fold(0i64, |value, byte| (value << 8) | i64::from(*byte));
    let signed = |raw: &[u8]| {
        let bits = raw.len() * 8;
        let value = int(raw);
        if bits < 64 && value & (1 << (bits - 1)) != 0 {
            value - (1 << bits)
        } else {
            value
        }
    };

    let mut headers = Vec::new();
    while !bytes.is_empty() {
        let length = take(&mut bytes, 1)?[0] as usize;
        let name = String::from_utf8(take(&mut bytes, length)?).map_err(|_| invalid())?;
        let value = match take(&mut bytes, 1)?[0] {
            0 => HeaderValue::Bool(true),
            1 => HeaderValue::Bool(false),
            2 => HeaderValue::Integer(signed(&take(&mut bytes, 1)?)),
            3 => HeaderValue::Integer(signed(&take(&mut bytes, 2)?)),
            4 => HeaderValue::Integer(signed(&take(&mut bytes, 4)?)),
            5 => HeaderValue::Integer(signed(&take(&mut bytes, 8)?)),
            6 => {
                let length = int(&take(&mut bytes, 2)?) as usize;
                HeaderValue::Bytes(take(&mut bytes, length)?)
            }
            7 => {
                let length = int(&take(&mut bytes, 2)?) as usize;
                HeaderValue::String(String::from_utf8(take(&mut bytes, length)?).map_err(|_| invalid())?)
            }
            8 => HeaderValue::Timestamp(signed(&take(&mut bytes, 8)?)),
            9 => {
                let raw = take(&mut bytes, 16)?;
                let mut uuid = [0u8; 16];
                uuid.copy_from_slice(&raw);
                HeaderValue::Uuid(uuid)
            }
            _ => return Err(invalid()),
        };
        headers.push((name, value));
    }
    Ok(headers)
}

/// CRC-32 (IEEE), as the framing's checksums use.
pub(crate) fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(headers: &[(&str, &str)], payload: &[u8]) -> Vec<u8> {
        let mut encoded = Vec::new();
        for (name, value) in headers {
            encoded.push(name.len() as u8);
            encoded.extend_from_slice(name.as_bytes());
            encoded.push(7);
            encoded.extend_from_slice(&(value.len() as u16).to_be_bytes());
            encoded.extend_from_slice(value.as_bytes());
        }
        let total = (12 + encoded.len() + payload.len() + 4) as u32;
        let mut out = Vec::new();
        out.extend_from_slice(&total.to_be_bytes());
        out.extend_from_slice(&(encoded.len() as u32).to_be_bytes());
        out.extend_from_slice(&crc32(&out).to_be_bytes());
        out.extend_from_slice(&encoded);
        out.extend_from_slice(payload);
        out.extend_from_slice(&crc32(&out).to_be_bytes());
        out
    }

    #[test]
    fn crc32_matches_the_check_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn decodes_split_frames() {
        let mut bytes = frame(&[(":event-type", "messageStop")], br#"{"stopReason":"end_turn"}"#);
        bytes.extend(frame(&[(":event-type", "metadata")], b"{}"));
        let mut decoder = Decoder::default();
        let mut messages = Vec::new();
        for chunk in bytes.chunks(5) {
            decoder.feed(chunk);
            while let Some(message) = decoder.next().unwrap() {
                messages.push(message);
            }
        }
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].header(":event-type"), Some("messageStop"));
        assert_eq!(messages[0].payload, br#"{"stopReason":"end_turn"}"#);
    }

    #[test]
    fn rejects_corrupted_frames() {
        let mut bytes = frame(&[(":event-type", "metadata")], b"{}");
        let last = bytes.len() - 5;
        bytes[last] ^= 1;
        let mut decoder = Decoder::default();
        decoder.feed(&bytes);
        assert_eq!(decoder.next(), Err("Message checksum mismatch".to_owned()));
    }
}
