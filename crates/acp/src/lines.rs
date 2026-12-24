//! The agent's output, read line by line within bounds. A line that is too long, not UTF-8, not
//! JSON or nested too deeply is reported with its place and the reading goes on.

use std::io::BufRead;

use serde_json::Value;

/// The longest line read; a longer one is skipped.
pub const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;
/// The deepest nesting of objects and arrays read.
pub const MAX_DEPTH: usize = 64;

/// Why a line could not be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineFault {
    TooLong,
    NotUtf8,
    NotJson,
    TooDeep,
}

impl std::fmt::Display for LineFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::TooLong => "longer than 8 MiB",
            Self::NotUtf8 => "not valid UTF-8",
            Self::NotJson => "not JSON",
            Self::TooDeep => "nested too deeply",
        })
    }
}

/// One line of output. `number` counts every line read, the first being 1.
#[derive(Debug, PartialEq)]
pub enum Line {
    Message { number: u64, value: Value },
    Bad { number: u64, fault: LineFault },
}

/// Reads [`Line`]s from the agent's output.
pub struct LineReader<R> {
    reader: R,
    number: u64,
    max_bytes: usize,
}

impl<R: BufRead> LineReader<R> {
    pub fn new(reader: R, max_bytes: usize) -> Self {
        Self { reader, number: 0, max_bytes }
    }

    /// The next line that is not blank; `None` at the end of the output or when it can't be read.
    pub fn next_line(&mut self) -> Option<Line> {
        loop {
            let bytes = match craft_jsonrpc::read_line(&mut self.reader, self.max_bytes) {
                Ok(Some(bytes)) => bytes,
                Ok(None) | Err(craft_jsonrpc::LineError::Io(_)) => return None,
                Err(craft_jsonrpc::LineError::TooLong) => {
                    self.number += 1;
                    self.skip_line();
                    return Some(Line::Bad { number: self.number, fault: LineFault::TooLong });
                }
            };
            self.number += 1;
            if !bytes.iter().all(u8::is_ascii_whitespace) {
                return Some(self.parse(&bytes));
            }
        }
    }

    fn parse(&self, bytes: &[u8]) -> Line {
        let number = self.number;
        let bad = |fault| Line::Bad { number, fault };
        if std::str::from_utf8(bytes).is_err() {
            return bad(LineFault::NotUtf8);
        }
        if too_deep(bytes, MAX_DEPTH) {
            return bad(LineFault::TooDeep);
        }
        let limits = craft_jsonrpc::Limits { max_message_bytes: self.max_bytes, ..craft_jsonrpc::Limits::default() };
        match craft_jsonrpc::parse_json(bytes, limits) {
            Ok(value) => Line::Message { number, value },
            Err(_) => bad(LineFault::NotJson),
        }
    }

    /// Throw away the rest of the line being read, without keeping it.
    fn skip_line(&mut self) {
        loop {
            let Ok(bytes) = self.reader.fill_buf() else { return };
            if bytes.is_empty() {
                return;
            }
            let newline = bytes.iter().position(|&byte| byte == b'\n');
            let used = newline.map_or(bytes.len(), |at| at + 1);
            self.reader.consume(used);
            if newline.is_some() {
                return;
            }
        }
    }
}

/// Whether objects and arrays in `bytes` nest deeper than `max`; brackets inside strings don't count.
fn too_deep(bytes: &[u8], max: usize) -> bool {
    let mut depth = 0_usize;
    let mut in_string = false;
    let mut escaped = false;
    for &byte in bytes {
        if in_string {
            match byte {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'{' | b'[' => {
                depth += 1;
                if depth > max {
                    return true;
                }
            }
            b'}' | b']' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn all(input: &[u8], max: usize) -> Vec<Line> {
        let mut reader = LineReader::new(std::io::Cursor::new(input.to_vec()), max);
        std::iter::from_fn(|| reader.next_line()).collect()
    }

    fn bad(number: u64, fault: LineFault) -> Line {
        Line::Bad { number, fault }
    }

    #[test]
    fn each_fault_names_its_line_and_the_reading_goes_on() {
        let mut input = Vec::new();
        input.extend_from_slice(b"not json\n");
        input.extend_from_slice(b"\n");
        input.extend_from_slice(&[0xff, 0xfe, b'\n']);
        input.extend_from_slice(format!("{}{}\n", "[".repeat(MAX_DEPTH + 1), "]".repeat(MAX_DEPTH + 1)).as_bytes());
        input.extend_from_slice(b"{\"a\":1}\r\n");
        assert_eq!(
            all(&input, MAX_LINE_BYTES),
            vec![
                bad(1, LineFault::NotJson),
                bad(3, LineFault::NotUtf8),
                bad(4, LineFault::TooDeep),
                Line::Message { number: 5, value: json!({"a": 1}) },
            ]
        );
    }

    #[test]
    fn a_line_over_the_limit_is_skipped_to_its_end() {
        let input = format!("\"{}\"\n{{}}\n", "x".repeat(100));
        assert_eq!(all(input.as_bytes(), 16), vec![bad(1, LineFault::TooLong), Line::Message { number: 2, value: json!({}) }]);
        // The last line may have no newline, and may be the long one.
        assert_eq!(all("x".repeat(40).as_bytes(), 16), vec![bad(1, LineFault::TooLong)]);
    }

    #[test]
    fn nesting_at_the_limit_is_read_and_brackets_in_strings_do_not_count() {
        let deep = format!("{}{}", "[".repeat(MAX_DEPTH), "]".repeat(MAX_DEPTH));
        assert!(!too_deep(deep.as_bytes(), MAX_DEPTH));
        let text = format!("[\"{}\\\"{{\"]", "[".repeat(MAX_DEPTH * 2));
        assert!(!too_deep(text.as_bytes(), MAX_DEPTH));
    }
}
