//! Incremental data-field decoding independent of HTTP body chunk boundaries.
const MAX_STREAM_BYTES: usize = 256 * 1024;

#[derive(Default)]
pub(super) struct Decoder {
    consumed: usize,
    line: Vec<u8>,
    data: String,
    data_lines: usize,
    skip_lf: bool,
    saw_line: bool,
}

impl Decoder {
    pub fn push(
        &mut self,
        bytes: &[u8],
        mut receive: impl FnMut(&str) -> Result<bool, &'static str>,
    ) -> Result<bool, &'static str> {
        for &byte in bytes {
            self.consumed += 1;
            if self.consumed > MAX_STREAM_BYTES {
                return Err("probe.invalid_stream");
            }
            if std::mem::take(&mut self.skip_lf) && byte == b'\n' {
                continue;
            }
            if !matches!(byte, b'\r' | b'\n') {
                self.line.push(byte);
                continue;
            }
            self.skip_lf = byte == b'\r';
            let line = std::str::from_utf8(&self.line).map_err(|_| "probe.invalid_stream")?;
            let line = if std::mem::replace(&mut self.saw_line, true) {
                line
            } else {
                line.strip_prefix('\u{feff}').unwrap_or(line)
            };
            if line.is_empty() {
                if !self.data.is_empty() && receive(&self.data)? {
                    return Ok(true);
                }
                self.data.clear();
                self.data_lines = 0;
            } else if let Some(value) = line.trim_end().strip_prefix("data:") {
                if self.data_lines > 0 {
                    self.data.push('\n');
                }
                self.data.push_str(value.trim_start());
                self.data_lines += 1;
            }
            self.line.clear();
        }
        Ok(false)
    }
}
