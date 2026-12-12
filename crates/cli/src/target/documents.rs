//! Incremental JSONL input, preserving the JSON stream parser's support for
//! whitespace-separated values and records spanning multiple lines.
use super::*;
use std::io::BufRead;

type Documents = Box<dyn Iterator<Item = Result<DataDocument, CliError>> + Send>;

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
            match read_group(&mut *reader, &mut buffer) {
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

// Only find complete lines here. The existing parser validates all JSON syntax,
// including string escapes and arbitrary-precision numbers.
fn read_group(
    reader: &mut dyn BufRead,
    buffer: &mut Vec<u8>,
) -> Result<Option<Vec<MaterializedValue>>, String> {
    buffer.clear();
    let mut depth = 0usize;
    loop {
        let start = buffer.len();
        if reader
            .read_until(b'\n', buffer)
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
    match unmarshal_json_stream(buffer).map_err(|e| e.to_string())? {
        MaterializedValue::List(list) => Ok(Some(list.elements)),
        _ => unreachable!("JSON stream always returns a list"),
    }
}
