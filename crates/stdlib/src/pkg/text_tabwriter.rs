//! Elastic tab stops for CUE's text/tabwriter.Write.
use crate::helpers::{require_bytes_or_str, unwrap_default};
use crate::traits::{DefaultStdlibPackage, StdlibPackage};
use rscue_core::{MaterializedValue, ValidatorError, ValueKind, ValueView, ValueViewExt};

pub fn build_package() -> impl StdlibPackage {
    DefaultStdlibPackage::new("text/tabwriter").with_fn("Write", 1, 1, write)
}

fn write(args: &[&dyn ValueView]) -> Result<MaterializedValue, ValidatorError> {
    const NAME: &str = "text/tabwriter.Write";
    let value = unwrap_default(args[0]);
    let mut lines = Vec::new();
    let bytes = if value.kind() == ValueKind::List {
        for line in value.iter_list() {
            lines.extend_from_slice(require_bytes_or_str(line, NAME)?);
            lines.push(b'\n');
        }
        &lines[..]
    } else {
        require_bytes_or_str(value, NAME)?
    };
    Ok(MaterializedValue::string(align(&String::from_utf8_lossy(
        bytes,
    ))))
}

fn align(text: &str) -> String {
    // Each uninterrupted vertical run of tab-terminated cells has one
    // shared width. Short rows end only the runs they no longer occupy.
    let mut active = Vec::<usize>::new();
    let mut widths = Vec::new();
    let mut cells = Vec::new();
    for line in text.split_inclusive(['\n', '\x0c']) {
        let terminated = line.ends_with(['\n', '\x0c']);
        let row = if terminated {
            &line[..line.len() - 1]
        } else {
            // A final tab without a following cell doesn't produce padding.
            line.strip_suffix(['\t', '\x0b']).unwrap_or(line)
        };
        let mut parts = row.split(['\t', '\x0b']).peekable();
        let mut column = 0;
        while let Some(cell) = parts.next() {
            if parts.peek().is_none() {
                cells.push((cell, None));
                break;
            }
            if active.len() == column {
                active.push(widths.len());
                widths.push(0);
            }
            let group = active[column];
            let width = cell.chars().count();
            widths[group] = widths[group].max(width + 1);
            cells.push((cell, Some((group, width))));
            column += 1;
        }
        if terminated {
            cells.push(("\n", None));
        }
        if line.ends_with('\x0c') {
            active.clear();
        } else {
            active.truncate(column);
        }
    }
    let mut output = String::with_capacity(text.len());
    for (text, position) in cells {
        output.push_str(text);
        if let Some((group, width)) = position {
            output.extend(std::iter::repeat_n(' ', widths[group] - width));
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::align;
    #[test]
    fn uneven_rows_break_only_the_missing_columns() {
        assert_eq!(
            align("a\tb\tc\nlonglong\tz\nq\tvery\tz"),
            "a        b c\nlonglong z\nq        very z"
        );
        assert_eq!(align("a\tb\nalpha\t"), "a b\nalpha");
        assert_eq!(align("a\t\n"), "a \n");
        assert_eq!(align("a\x0bb\x0caabb\tc"), "a b\naabb c");
        assert_eq!(align("é\ta\nあい\tz\n"), "é  a\nあい z\n");
    }
}
