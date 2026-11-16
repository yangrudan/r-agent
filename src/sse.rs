use anyhow::{bail, Context, Result};

const MAX_EVENT_BYTES: usize = 8 * 1024 * 1024;

/// 按字节缓冲，直到完整行才解码，保证 UTF-8 字符跨网络块时不丢失。
#[derive(Default)]
pub struct SseParser {
    line: Vec<u8>,
    data: Vec<String>,
    size: usize,
    after_cr: bool,
    first_line: bool,
}

impl SseParser {
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<String>> {
        let mut events = Vec::new();
        for &byte in bytes {
            if self.after_cr {
                self.after_cr = false;
                if byte == b'\n' {
                    continue;
                }
            }
            match byte {
                b'\r' | b'\n' => {
                    self.end_line(&mut events)?;
                    self.after_cr = byte == b'\r';
                }
                _ => {
                    self.line.push(byte);
                    self.size += 1;
                    if self.size > MAX_EVENT_BYTES {
                        bail!("SSE 事件超过 8 MiB");
                    }
                }
            }
        }
        Ok(events)
    }

    fn end_line(&mut self, events: &mut Vec<String>) -> Result<()> {
        let bytes = std::mem::take(&mut self.line);
        let mut line = std::str::from_utf8(&bytes).context("SSE 含无效 UTF-8")?;
        if !self.first_line {
            line = line.strip_prefix('\u{feff}').unwrap_or(line);
            self.first_line = true;
        }
        if line.is_empty() {
            if !self.data.is_empty() {
                events.push(self.data.join("\n"));
            }
            self.data.clear();
            self.size = 0;
        } else if !line.starts_with(':') {
            let (field, value) = line.split_once(':').unwrap_or((line, ""));
            if field == "data" {
                self.data
                    .push(value.strip_prefix(' ').unwrap_or(value).to_owned());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_byte_can_be_a_network_chunk() {
        let wire = "\u{feff}: heartbeat\r\ndata: 你好\r\ndata: world\r\n\r\ndata: [DONE]\n\n";
        let mut parser = SseParser::default();
        let mut events = Vec::new();
        for byte in wire.as_bytes() {
            events.extend(parser.push(&[*byte]).unwrap());
        }
        assert_eq!(events, ["你好\nworld", "[DONE]"]);
    }

    #[test]
    fn dispatch_requires_blank_line() {
        let mut parser = SseParser::default();
        assert!(parser
            .push(b"event: message\ndata: incomplete\n")
            .unwrap()
            .is_empty());
        assert_eq!(parser.push(b"\n").unwrap(), ["incomplete"]);
    }
}
