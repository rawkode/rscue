//! Incremental JSONL input, preserving the JSON stream parser's support for
//! whitespace-separated values and records spanning multiple lines.
use super::*;
use std::io::BufRead;

pub(super) type Documents = Box<dyn Iterator<Item = Result<DataDocument, CliError>> + Send>;

pub(super) fn read(dir: &Path, spec: &DataFileSpec, fs: &impl FileSystem) -> Documents {
    if spec.format != DataFormat::JsonLines {
        return match parse_data_file(dir, spec, fs) {
            Ok(docs) => Box::new(docs.into_iter().map(Ok)),
            Err(error) => Box::new(std::iter::once(Err(error))),
        };
    }
    let path = spec.path.clone();
    let mut reader = match fs.open_reader(&dir.join(&path)) {
        Ok(reader) => reader,
        Err(err) => {
            return Box::new(std::iter::once(Err(CliError::DataParse {
                path,
                message: err.to_string(),
            })));
        }
    };
    let mut buffer = Vec::new();
    let mut encoding = Encoding::Start;
    let mut values = Vec::new().into_iter();
    let mut doc_index = 0;
    Box::new(std::iter::from_fn(move || {
        loop {
            if let Some(value) = values.next() {
                let doc = DataDocument {
                    path: path.clone(),
                    doc_index,
                    value,
                };
                doc_index += 1;
                return Some(Ok(doc));
            }
            match read_group(&mut *reader, &mut buffer, &mut encoding) {
                Ok(None) => return None,
                Ok(Some(rows)) => values = rows.into_iter(),
                Err(message) => {
                    return Some(Err(CliError::DataParse {
                        path: path.clone(),
                        message,
                    }));
                }
            }
        }
    }))
}

// Keep a file's encoding across records. Reading to an LF byte alone can
// split a UTF-16 code unit (including non-newlines such as U+010A).
enum Encoding {
    Start,
    Utf8,
    Utf16 { raw: Vec<u8>, newline: [u8; 2] },
}

impl Encoding {
    fn read_line(&mut self, reader: &mut dyn BufRead, out: &mut Vec<u8>) -> std::io::Result<usize> {
        let start = out.len();
        if matches!(self, Self::Start) {
            let n = reader.read_until(b'\n', out)?;
            let newline = match out.as_slice() {
                [0xff, 0xfe, ..] => [10, 0],
                [0xfe, 0xff, ..] => [0, 10],
                _ => {
                    *self = Self::Utf8;
                    if out.starts_with(b"\xef\xbb\xbf") {
                        out.drain(..3);
                    }
                    return Ok(n);
                }
            };
            *self = Self::Utf16 {
                raw: std::mem::take(out),
                newline,
            };
        }
        let Self::Utf16 { raw, newline } = self else {
            return reader.read_until(b'\n', out);
        };
        // Retain the original BOM for decode_source on each line.
        loop {
            if raw.len() % 2 != 0 {
                let mut byte = [0];
                if reader.read(&mut byte)? == 0 {
                    break;
                }
                raw.push(byte[0]);
            }
            if raw.ends_with(newline) || reader.read_until(b'\n', raw)? == 0 {
                break;
            }
        }
        out.extend_from_slice(rscue_core::decode_source(raw).as_bytes());
        raw.truncate(2);
        Ok(out.len() - start)
    }
}

// Only find complete lines here. The existing parser validates all JSON syntax,
// including string escapes and arbitrary-precision numbers.
fn read_group(
    reader: &mut dyn BufRead,
    buffer: &mut Vec<u8>,
    encoding: &mut Encoding,
) -> Result<Option<Vec<MaterializedValue>>, String> {
    buffer.clear();
    let mut depth = 0usize;
    loop {
        let start = buffer.len();
        if encoding
            .read_line(reader, buffer)
            .map_err(|e| e.to_string())?
            == 0
        {
            if start == 0 {
                return Ok(None);
            }
            break;
        }
        let mut quoted = false;
        let mut escaped = false;
        for &byte in &buffer[start..] {
            match byte {
                _ if escaped => escaped = false,
                b'\\' if quoted => escaped = true,
                b'"' => quoted = !quoted,
                b'{' | b'[' if !quoted => depth += 1,
                b'}' | b']' if !quoted => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
        if depth == 0 || quoted {
            break;
        }
    }
    let source = String::from_utf8_lossy(buffer);
    match rscue_stdlib::json_fmt::unmarshal_json_stream_str(&source).map_err(|e| e.to_string())? {
        MaterializedValue::List(list) => Ok(Some(list.elements)),
        _ => unreachable!("JSON stream always returns a list"),
    }
}
