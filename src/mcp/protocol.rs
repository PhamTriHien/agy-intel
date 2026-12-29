use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const MAX_MCP_FRAME_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FramingMode {
    Newline,
    ContentLength,
}

pub async fn read_mcp_message<R: AsyncBufRead + Unpin>(
    reader: &mut R,
) -> Result<Option<(Value, FramingMode)>, String> {
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader
            .read_line(&mut line)
            .await
            .map_err(|e| format!("stdin read error: {e}"))?;
        if n == 0 {
            return Ok(None);
        }

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        if trimmed.starts_with('{') {
            if trimmed.len() > MAX_MCP_FRAME_BYTES {
                return Err("MCP newline JSON frame exceeds 16 MiB limit".to_string());
            }
            let val = serde_json::from_str::<Value>(trimmed)
                .map_err(|e| format!("invalid JSON-RPC frame: {e}"))?;
            return Ok(Some((val, FramingMode::Newline)));
        }

        if let Some(rest) = trimmed
            .to_ascii_lowercase()
            .strip_prefix("content-length:")
        {
            let content_len = rest
                .trim()
                .parse::<usize>()
                .map_err(|_| "invalid Content-Length header value".to_string())?;
            if content_len > MAX_MCP_FRAME_BYTES {
                return Err("MCP Content-Length exceeds 16 MiB limit".to_string());
            }

            loop {
                line.clear();
                let hn = reader
                    .read_line(&mut line)
                    .await
                    .map_err(|e| format!("stdin header read error: {e}"))?;
                if hn == 0 {
                    return Ok(None);
                }
                if line.trim().is_empty() {
                    break;
                }
            }

            let mut body = vec![0u8; content_len];
            reader
                .read_exact(&mut body)
                .await
                .map_err(|e| format!("stdin body read error: {e}"))?;
            let val = serde_json::from_slice::<Value>(&body)
                .map_err(|e| format!("invalid Content-Length JSON-RPC body: {e}"))?;
            return Ok(Some((val, FramingMode::ContentLength)));
        }

        return Err(format!(
            "unrecognized MCP stdio frame prefix: '{}'",
            trimmed.chars().take(32).collect::<String>()
        ));
    }
}

pub async fn write_mcp_message<W: AsyncWrite + Unpin>(
    writer: &mut W,
    msg: &Value,
    mode: FramingMode,
) -> Result<(), String> {
    let serialized =
        serde_json::to_string(msg).map_err(|e| format!("JSON serialize error: {e}"))?;
    match mode {
        FramingMode::ContentLength => {
            let header = format!("Content-Length: {}\r\n\r\n", serialized.len());
            writer
                .write_all(header.as_bytes())
                .await
                .map_err(|e| format!("stdout write error: {e}"))?;
            writer
                .write_all(serialized.as_bytes())
                .await
                .map_err(|e| format!("stdout write error: {e}"))?;
        }
        FramingMode::Newline => {
            writer
                .write_all(serialized.as_bytes())
                .await
                .map_err(|e| format!("stdout write error: {e}"))?;
            writer
                .write_all(b"\n")
                .await
                .map_err(|e| format!("stdout newline write error: {e}"))?;
        }
    }
    writer
        .flush()
        .await
        .map_err(|e| format!("stdout flush error: {e}"))?;
    Ok(())
}
