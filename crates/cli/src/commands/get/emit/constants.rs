use super::{BTreeMap, Declaration, Expr, Options, Package, definition, is_numeric, spelling};
use gosyn::token::Operator;

#[derive(Default)]
pub(super) struct Constants {
    values: BTreeMap<String, String>,
    enums: BTreeMap<String, Vec<String>>,
}

impl Constants {
    pub fn collect(package: &Package, options: &Options<'_>) -> Self {
        let mut out = Self::default();
        let mut numbers = sizes(package);
        for decl in package.files.iter().flat_map(|f| &f.decl) {
            let Declaration::Const(decl) = decl else {
                continue;
            };
            let mut previous = None;
            for (i, spec) in decl.specs.iter().enumerate() {
                if !spec.values.is_empty() {
                    previous = Some(spec);
                }
                let Some(source) = previous else {
                    continue;
                };
                for (ident, expr) in spec.name.iter().zip(&source.values) {
                    let name = &ident.name;
                    let mut value = if let Some(n) = integer(expr, i as i128, &numbers) {
                        numbers.insert(name.clone(), n);
                        if let Expr::BasicLit(lit) = expr
                            && lit.value.starts_with('0')
                            && lit.value.len() > 1
                            && lit.value.chars().all(|c| ('0'..='7').contains(&c))
                        {
                            format!("0o{}", &lit.value[1..])
                        } else {
                            n.to_string()
                        }
                    } else if let Some((num, den)) = fraction(expr) {
                        if den == 1 {
                            format!("{num}.0")
                        } else {
                            format!("{num} / {den}")
                        }
                    } else if let Expr::BasicLit(lit) = expr {
                        go_string(&lit.value).unwrap_or_else(|| lit.value.clone())
                    } else if let Expr::Ident(id) = expr
                        && matches!(id.name.as_str(), "true" | "false")
                    {
                        id.name.clone()
                    } else {
                        continue;
                    };
                    if name == "_" || options.omitted(package, name) {
                        continue;
                    }
                    if let Some(ty) = &source.typ {
                        let ty = spelling(ty);
                        if is_numeric(&ty) || matches!(ty.as_str(), "bool" | "string") {
                            value = format!("{ty} & {value}");
                        } else if !options.omitted(package, &ty) {
                            out.enums.entry(ty.clone()).or_default().push(name.clone());
                            value = format!("{} & {value}", definition(&ty));
                        }
                    }
                    if let Expr::Call(c) = expr {
                        let typ = if spelling(&c.func) == "unsafe.Sizeof" {
                            "uint64"
                        } else {
                            "int"
                        };
                        value = format!("{typ} & {value}");
                    } else if source.typ.is_none() && duration(expr) {
                        value = format!("int & {value}");
                    }
                    out.values.insert(name.clone(), value);
                }
            }
        }
        out
    }
    pub fn get(&self, name: &str) -> Option<&str> {
        self.values.get(name).map(String::as_str)
    }

    pub fn append_enum(&self, name: &str, out: &mut String) {
        if !name.starts_with(char::is_uppercase) {
            return;
        }
        let Some(values) = self.enums.get(name) else {
            return;
        };
        let names = values.iter().map(|s| definition(s)).collect::<Vec<_>>();
        out.push_str(&format!(
            " // #enum{name}\n\n#enum{name}:\n{}",
            names.join(" |\n")
        ));
        if let Some(value) = self.values.get(&values[0])
            && value.contains('"')
        {
            return;
        }
        let members = values
            .iter()
            .zip(names)
            .map(|(k, v)| format!("{k}: {v}"))
            .collect::<Vec<_>>();
        let fields = if members.len() == 1 {
            members[0].clone()
        } else {
            format!("{{\n{}\n}}", members.join("\n"))
        };
        out.push_str(&format!("\n\n#values_{name}: {fields}"));
    }
}

fn integer(expr: &Expr, iota: i128, numbers: &BTreeMap<String, i128>) -> Option<i128> {
    match expr {
        Expr::Call(call) if call.args.len() == 1 => numbers
            .get(&format!(
                "{}({})",
                spelling(&call.func),
                spelling(&call.args[0])
            ))
            .copied(),
        Expr::Ident(id) if id.name == "iota" => Some(iota),
        Expr::Selector(s) if spelling(&s.x) == "time" => match s.sel.name.as_str() {
            "Nanosecond" => Some(1),
            "Microsecond" => Some(1_000),
            "Millisecond" => Some(1_000_000),
            "Second" => Some(1_000_000_000),
            "Minute" => Some(60_000_000_000),
            "Hour" => Some(3_600_000_000_000),
            _ => None,
        },
        Expr::Ident(id) => numbers.get(&id.name).copied(),
        Expr::BasicLit(lit) => {
            let s = lit.value.replace('_', "");
            if s.starts_with("0x") || s.starts_with("0X") {
                i128::from_str_radix(&s[2..], 16).ok()
            } else if s.starts_with('0') && s.len() > 1 {
                i128::from_str_radix(s.trim_start_matches("0o"), 8).ok()
            } else {
                s.parse().ok()
            }
        }
        Expr::Paren(p) => integer(&p.expr, iota, numbers),
        Expr::Operation(op) => {
            let x = integer(&op.x, iota, numbers)?;
            let Some(rhs) = &op.y else {
                return match op.op {
                    Operator::Sub => x.checked_neg(),
                    Operator::Add => Some(x),
                    Operator::Xor => Some(!x),
                    _ => None,
                };
            };
            let y = integer(rhs, iota, numbers)?;
            match op.op {
                Operator::Add => x.checked_add(y),
                Operator::Sub => x.checked_sub(y),
                Operator::Star => x.checked_mul(y),
                Operator::Shl => x.checked_shl(y.try_into().ok()?),
                Operator::Shr => x.checked_shr(y.try_into().ok()?),
                Operator::Or => Some(x | y),
                Operator::And => Some(x & y),
                Operator::Xor => Some(x ^ y),
                Operator::Quo => x.checked_div(y),
                Operator::Rem => x.checked_rem(y),
                _ => None,
            }
        }
        _ => None,
    }
}
// Go permits octal and byte escapes in interpreted strings. Decode as bytes
// first since a Go string need not be UTF-8. Leave the original spelling next
// to an escape sequence that CUE cannot represent directly.
fn go_string(s: &str) -> Option<String> {
    if s.starts_with('\x60') {
        return Some(super::schema::quoted(&super::unquote(s)));
    }
    let raw = s.strip_prefix('"')?.strip_suffix('"')?;
    let mut literal = String::from("'");
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                let next = chars.next()?;
                if next != '"' {
                    literal.push('\\');
                }
                literal.push(next);
            }
            '\'' => literal.push_str("\\'"),
            _ => literal.push(c),
        }
    }
    literal.push('\'');
    let bytes = rscue_parser::unquote_bytes(&literal).ok()?;
    let encoded = match std::str::from_utf8(&bytes) {
        Ok(decoded) => super::schema::quoted(decoded),
        Err(_) => crate::target::materialized_to_cue_expr(&rscue_core::MaterializedValue::Bytes(
            Some(bytes),
        )),
    };
    Some(if encoded == s {
        encoded
    } else {
        format!("{encoded} // {s}")
    })
}

fn duration(expr: &Expr) -> bool {
    match expr {
        Expr::Operation(op) => duration(&op.x) || op.y.as_deref().is_some_and(duration),
        Expr::Selector(s) => spelling(&s.x) == "time",
        _ => false,
    }
}
// Constants can depend on the *type* of a variable initializer without
// executing it. Record only sizes and lengths we can establish statically.
fn sizes(package: &Package) -> BTreeMap<String, i128> {
    let mut known = BTreeMap::new();
    for d in package.files.iter().flat_map(|f| &f.decl) {
        let Declaration::Variable(decl) = d else {
            continue;
        };
        for s in &decl.specs {
            for (name, expr) in s.name.iter().zip(&s.values) {
                if let Expr::CompositeLit(c) = expr
                    && let Expr::TypeArray(array) = &*c.typ
                {
                    let mut len = 0i128;
                    let mut index = 0;
                    for el in &c.val.values {
                        if let Some(gosyn::ast::Element::Expr(key)) = &el.key {
                            let Some(n) = integer(key, 0, &known) else {
                                len = -1;
                                break;
                            };
                            index = n;
                        }
                        index = index.saturating_add(1);
                        len = len.max(index);
                    }
                    if let Some(n) = integer(&array.len, 0, &known) {
                        len = n;
                    }
                    if len >= 0 {
                        known.insert(format!("len({})", name.name), len);
                    }
                }
                let ty = if let Some(explicit) = &s.typ {
                    Some(explicit)
                } else if let Expr::Call(call) = expr
                    && let Expr::FuncLit(f) = &*call.func
                    && let [result] = &f.typ.result.list[..]
                {
                    Some(&result.typ)
                } else {
                    None
                };
                if let Some(ty) = ty {
                    let bytes = match spelling(ty).as_str() {
                        "bool" | "byte" | "int8" | "uint8" => 1,
                        "uint16" | "int16" => 2,
                        "uint32" | "int32" | "rune" | "float32" => 4,
                        "int64" | "uint64" | "float64" | "complex64" => 8,
                        "int" | "uint" | "uintptr" => std::mem::size_of::<usize>() as i128,
                        _ => continue,
                    };
                    known.insert(format!("unsafe.Sizeof({})", name.name), bytes);
                }
            }
        }
    }
    known
}

fn fraction(expr: &Expr) -> Option<(i128, i128)> {
    let (num, den) = match expr {
        Expr::BasicLit(lit) => {
            let s = lit.value.replace('_', "");
            if let Some((whole, fraction)) = s.split_once('.') {
                let scale = 10_i128.checked_pow(fraction.len().try_into().ok()?)?;
                (format!("{whole}{fraction}").parse().ok()?, scale)
            } else {
                (s.parse().ok()?, 1)
            }
        }
        Expr::Operation(op) if op.op == Operator::Quo => {
            let (a, b) = fraction(&op.x)?;
            let (c, d) = fraction(op.y.as_deref()?)?;
            (a.checked_mul(d)?, b.checked_mul(c)?)
        }
        _ => return None,
    };
    if den <= 0 {
        return None;
    }
    let (mut a, mut b) = (num, den);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    Some((num / a, den / a))
}
