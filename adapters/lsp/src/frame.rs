//! The frames of the base protocol: a header block with `Content-Length`, an empty line, a JSON
//! text. Anything else on a server's standard output is an error: what follows it cannot be told
//! from content.

use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt};

/// The longest header block that is read.
const MAX_HEADER_BYTES: u64 = 8 * 1024;
/// The longest message that is read. The outline of a file of 2 MiB is about 15 MB.
const MAX_MESSAGE_BYTES: u64 = 64 << 20;

/// The next message, `None` at the end of the stream. An error completes "the server ...".
pub(crate) async fn read<R: AsyncBufRead + Unpin>(
    reader: &mut R,
) -> Result<Option<Vec<u8>>, String> {
    let mut length = None;
    let mut line = Vec::new();
    let mut left = MAX_HEADER_BYTES;
    loop {
        line.clear();
        let read = (&mut *reader).take(left).read_until(b'\n', &mut line).await;
        let read = read.map_err(|error| format!("cannot be read from: {error}"))?;
        if read == 0 && left == MAX_HEADER_BYTES {
            return Ok(None);
        }
        left -= read as u64;
        let Some(header) = line.strip_suffix(b"\r\n") else {
            return Err("sent something that is not a message of the protocol".to_owned());
        };
        if header.is_empty() {
            break;
        }
        let header = String::from_utf8_lossy(header);
        let Some((name, value)) = header.split_once(':') else {
            return Err("sent something that is not a message of the protocol".to_owned());
        };
        if name.eq_ignore_ascii_case("content-length") {
            length = value.trim().parse::<u64>().ok();
        }
    }
    let Some(length) = length else {
        return Err("sent a message without a valid Content-Length".to_owned());
    };
    if length > MAX_MESSAGE_BYTES {
        return Err(format!(
            "sent a message of {length} bytes; at most {MAX_MESSAGE_BYTES} are read"
        ));
    }
    // The buffer grows with what arrives, not with what is announced.
    let mut message = Vec::new();
    let read = reader.take(length).read_to_end(&mut message).await;
    match read {
        Ok(read) if read as u64 == length => Ok(Some(message)),
        Ok(_) => Err("ended in the middle of a message".to_owned()),
        Err(error) => Err(format!("cannot be read from: {error}")),
    }
}

/// `message` with its header.
pub(crate) fn encode(message: &Value) -> Vec<u8> {
    let text = message.to_string();
    format!("Content-Length: {}\r\n\r\n{text}", text.len()).into_bytes()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    async fn all(mut bytes: &[u8]) -> Result<Vec<String>, String> {
        let mut messages = Vec::new();
        while let Some(message) = read(&mut bytes).await? {
            messages.push(String::from_utf8(message).unwrap());
        }
        Ok(messages)
    }

    #[tokio::test]
    async fn messages_are_read_one_after_the_other() {
        let mut bytes = encode(&json!({"a": "é"}));
        bytes.extend(b"content-length:  2 \r\nContent-Type: x\r\n\r\n{}Content-Length: 0\r\n\r\n");
        assert_eq!(all(&bytes).await.unwrap(), ["{\"a\":\"é\"}", "{}", ""]);
    }

    #[tokio::test]
    async fn anything_else_is_an_error() {
        let long = format!("X: {}\r\n\r\n", "x".repeat(MAX_HEADER_BYTES as usize));
        let endless = "x".repeat(MAX_HEADER_BYTES as usize + 10);
        let large = format!("Content-Length: {}\r\n\r\n", MAX_MESSAGE_BYTES + 1);
        for (bytes, reason) in [
            ("Welcome!\nContent-Length: 2\r\n\r\n{}", "not a message"),
            ("Welcome!\r\n\r\n", "not a message"),
            ("X: 1\r\n\r\n{}", "without a valid Content-Length"),
            (
                "Content-Length: x\r\n\r\n{}",
                "without a valid Content-Length",
            ),
            ("Content-Length: 3\r\n\r\n{}", "in the middle"),
            ("Content-Length: 3\r\n", "not a message"),
            (&*long, "not a message"),
            (&*endless, "not a message"),
            (&*large, "at most 67108864"),
        ] {
            let error = all(bytes.as_bytes()).await.unwrap_err();
            assert!(error.contains(reason), "{error}");
        }
    }
}
