use std::fmt::Write;

use super::{Options, layout::Layout};
use crate::{AstArena, InterpLit, InterpPart, Token, TokenKind as K};

#[derive(Default)]
struct Line {
    indent: usize,
    text: String,
    blank_before: bool,
    // Byte offset of the space before the RHS and the number of chained labels.
    value: Option<(usize, usize)>,
    attr: Option<usize>,
    comment: Option<usize>,
}

impl Line {
    fn finish(&mut self, lines: &mut Vec<Self>) {
        if !self.text.is_empty() {
            lines.push(std::mem::take(self));
        }
    }
}

#[derive(Default, Clone, Copy)]
struct Group {
    multiline: bool,
    imports: bool,
    list: bool,
    call: bool,
    indent: bool,
    has_comma: bool,
    alias: bool,
    bracket: bool,
    open_break: bool,
    close_break: bool,
    comma_after: Option<u32>,
}

fn fold_strings<'a>(src: &'a str, raw: &[Token<'a>], layout: &Layout) -> Vec<Token<'a>> {
    // Keep interpolation segments together, including nested strings. Their
    // literal whitespace cannot be inferred from the spacing between tokens.
    let mut tokens = Vec::with_capacity(raw.len());
    let mut end = 0;
    for &token in raw {
        if token.span.start < end || token.kind == K::Eof {
            continue;
        }
        let mut token = token;
        if let Some(lit) = layout.interpolation.get(&token.span.start) {
            let until = lit.span.end;
            token.slice = &src[token.span.start as usize..until as usize];
            token.kind = K::String;
            token.span.end = until;
            end = until;
        }
        tokens.push(token);
    }
    tokens
}

/// Work from the innermost strings out. Each interpolation is a single
/// operand of its enclosing expression, including its literal whitespace.
pub(super) fn interpolations(src: &str, raw: &[Token<'_>], arena: &AstArena, layout: &mut Layout) {
    for token in raw.iter().rev().filter(|t| t.kind == K::Interpolation) {
        let start = token.span.start;
        if let Some(&lit) = layout.interpolation.get(&start)
            && let Some(text) = interpolation(src, raw, arena, layout, lit)
            && text != src[start as usize..lit.span.end as usize]
        {
            layout.replacements.insert(start, text);
        }
    }
}

fn interpolation(
    src: &str,
    raw: &[Token<'_>],
    arena: &AstArena,
    layout: &Layout,
    lit: InterpLit,
) -> Option<String> {
    let start = lit.span.start as usize;
    let end = lit.span.end as usize;
    let literal = &src[start..end];
    let quotes = literal.trim_start_matches('#');
    let multi = quotes.starts_with("\"\"\"") || quotes.starts_with("'''");
    let indent = if multi {
        let (_, last) = literal.rsplit_once('\n')?;
        Some(&last[..last.len() - last.trim_start().len()])
    } else {
        None
    };

    let mut out = String::with_capacity(literal.len());
    let mut cursor = start;
    for part in arena.interp_parts(lit.parts) {
        let InterpPart::Expr { span, .. } = part else {
            continue;
        };
        let left = &src[cursor..span.start as usize];
        let right = &src[span.end as usize..end];
        let before = left.trim_end();
        let after = right.trim_start();
        // Preserve comments at either delimiter and expressions where
        // flattening would discard an implicit comma.
        if !before.ends_with('(') || !after.starts_with(')') {
            return None;
        }
        let leading = &left[before.len()..];
        let trailing = &right[..right.len() - after.len()];
        let balanced = multi && (leading.contains('\n') || trailing.contains('\n'));
        out.push_str(before);
        let first = raw.partition_point(|t| t.span.start < span.start);
        let last = raw.partition_point(|t| t.span.start < span.end);
        let tokens = fold_strings(src, &raw[first..last], layout);
        let groups = groups(src, &tokens, layout);
        let mut stack = Vec::new();
        let mut prev: Option<Token<'_>> = None;
        for (i, &token) in tokens.iter().enumerate() {
            if token.kind == K::Comment || token.slice.contains('\n') {
                return None;
            }
            let group = stack.last().copied().unwrap_or_default();
            if let Some(p) = prev {
                let gap = &src[p.span.end as usize..token.span.start as usize];
                if gap.contains('\n') && p.kind.triggers_comma() {
                    return None;
                }
                if gap.contains('\n')
                    && let Some(indent) = indent
                {
                    out.push('\n');
                    out.push_str(indent);
                    out.push_str(if balanced { "\t\t" } else { "\t" });
                } else if space(p, token, group, layout) {
                    out.push(' ');
                }
            } else if balanced {
                if leading.matches('\n').nth(1).is_some() {
                    out.push('\n');
                }
                out.push('\n');
                out.push_str(indent?);
                out.push('\t');
            }
            match token.kind {
                K::LParen | K::LBracket | K::LBrace => stack.push(groups[i]),
                K::RParen | K::RBracket | K::RBrace => {
                    stack.pop();
                }
                _ => {}
            }
            out.push_str(
                layout
                    .replacements
                    .get(&token.span.start)
                    .map_or(token.slice, String::as_str),
            );
            prev = Some(token);
        }
        if balanced {
            if trailing.matches('\n').nth(1).is_some() {
                out.push('\n');
            }
            out.push('\n');
            out.push_str(indent?);
        }
        cursor = end - after.len();
    }
    out.push_str(&src[cursor..end]);
    Some(out)
}

pub(super) fn format(
    src: &str,
    raw: &[Token<'_>],
    layout: &Layout,
    options: Options,
    compact: bool,
) -> String {
    let tokens = fold_strings(src, raw, layout);
    let groups = groups(src, &tokens, layout);
    if compact {
        return compact_tokens(&tokens, &groups, layout);
    }
    let mut stack = Vec::<Group>::new();
    let mut lines = Vec::new();
    let mut line = Line::default();
    let mut depth = 0usize;
    let mut prev: Option<Token<'_>> = None;
    let mut last_end = 0usize;
    let mut force_break = false;
    let mut paragraph = false;
    let mut line_start = 0;
    let mut line_level = 0;
    // Each explicit continuation lasts through its RHS, including nested
    // groups. A chain of operators at one precedence stays at one indent.
    let mut continuations = Vec::<u32>::new();
    for (i, &token) in tokens.iter().enumerate() {
        let start = token.span.start;
        let next = tokens.get(i + 1);
        let kind = token.kind;
        let group = stack.last().copied().unwrap_or_default();
        let gap = &src[last_end..start as usize];
        let empty = matches!(
            (prev.map(|p| p.kind), kind),
            (Some(K::LBrace), K::RBrace) | (Some(K::LBracket), K::RBracket)
        );
        let after_key = prev.is_some_and(|t| layout.for_keys.contains(&t.span.start));
        let newlines = if empty || after_key && kind != K::Comment {
            0
        } else {
            gap.bytes().filter(|&b| b == b'\n').count()
        };
        let closing = matches!(kind, K::RParen | K::RBracket | K::RBrace);
        let opening = matches!(kind, K::LParen | K::LBracket | K::LBrace);
        let next_line =
            next.is_none_or(|n| src[token.span.end as usize..n.span.start as usize].contains('\n'));
        last_end = token.span.end as usize;
        if after_key && kind == K::Comma {
            continue;
        }
        if after_key {
            line.text.push(',');
        }
        if kind == K::Comma {
            let trailing =
                next.is_none_or(|n| matches!(n.kind, K::RParen | K::RBrace | K::RBracket));
            let before_comment = next.is_some_and(|n| n.kind == K::Comment);
            if stack.is_empty() || group.imports {
                force_break = !before_comment;
                continue;
            }
            let preserve =
                group.call || (group.list && group.has_comma && !options.remove_list_commas);
            if trailing && !(next_line || group.close_break)
                || (next_line || before_comment || trailing) && !preserve
            {
                continue;
            }
        }
        if closing
            && let Some(g) = stack.pop()
            && g.indent
        {
            depth = depth.saturating_sub(1);
        }
        let at_top = stack.is_empty() && !closing;
        let is_paragraph = at_top && layout.paragraph.contains(&start);
        let starts_decl = at_top && layout.top_level.contains(&start);
        if force_break
            || newlines > 0 && !matches!(kind, K::Colon | K::Comma)
            || starts_decl
            || is_paragraph
            || (group.close_break && closing)
        {
            let after_comment = prev.is_some_and(|p| p.kind == K::Comment);
            line.finish(&mut lines);
            let doc = kind == K::Comment
                && newlines > 0
                && prev.is_some_and(|t| layout.section_after.contains(&t.span.end))
                && leads_decl(src, &tokens[i..]);
            paragraph |= newlines > 1 || (is_paragraph && !after_comment) || doc;
        }
        if line.text.is_empty() {
            line_start = start;
            line_level = stack.len();
            while continuations.last().is_some_and(|end| *end <= start) {
                continuations.pop();
            }
            if let Some(&end) = layout.continuations.get(&start) {
                continuations.push(end);
            }
            line.indent = depth + continuations.len();
            line.blank_before = paragraph && !lines.is_empty();
            paragraph = false;
        }
        force_break = false;
        let text = layout
            .replacements
            .get(&start)
            .map_or(token.slice, String::as_str);
        let multiline = opening && groups[i].multiline;
        if !line.text.is_empty() && prev.is_some_and(|p| space(p, token, group, layout)) {
            if let Some(&(field_start, count)) = layout.values.get(&start)
                && field_start == line_start
                && line.value.is_none()
                && !line.text.starts_with("let ")
                && !multiline
                && !text.contains('\n')
                && (options.align || !matches!(kind, K::LBracket | K::LBrace))
            {
                line.value = Some((line.text.len(), count));
            }
            if stack.len() == line_level && !line.text.ends_with(':') {
                match kind {
                    K::Attr if line.value.is_some() && line.attr.is_none() => {
                        line.attr = Some(line.text.len())
                    }
                    K::Comment => line.comment = Some(line.text.len()),
                    _ => {}
                }
            }
            line.text.push(' ');
        }
        match kind {
            K::Int | K::Float if text.contains('.') || kind == K::Float => {
                number(&mut line.text, text);
            }
            K::String | K::Bytes if text.contains('\n') => {
                multiline_string(&mut line.text, text, line.indent)
            }
            _ => line.text.push_str(text.trim_end()),
        }
        if opening {
            let new = groups[i];
            if new.indent {
                depth += 1;
            }
            force_break = (new.open_break || new.imports)
                && (next_line || !next.is_some_and(|n| n.kind == K::Comment));
            stack.push(new);
        }
        let outer = stack.last().copied().unwrap_or_default();
        if (outer.list && outer.has_comma && !options.remove_list_commas || outer.call)
            && outer.comma_after == Some(start)
        {
            line.text.push(',');
        }
        if kind == K::Comment {
            force_break = true;
        }
        prev = Some(token);
    }
    line.finish(&mut lines);
    align(&mut lines);
    let mut out = String::with_capacity(src.len());
    for line in lines {
        if line.blank_before {
            out.push('\n');
        }
        out.extend(std::iter::repeat_n('\t', line.indent));
        writeln!(out, "{}", line.text).unwrap();
    }
    if out.is_empty() {
        out.push('\n');
    }
    out
}

fn compact_tokens(tokens: &[Token<'_>], groups: &[Group], layout: &Layout) -> String {
    let mut result = String::new();
    let mut stack = Vec::new();
    let mut prev = None;
    for (i, &token) in tokens.iter().enumerate() {
        if token.kind == K::Comma
            && tokens
                .get(i + 1)
                .is_none_or(|next| matches!(next.kind, K::RParen | K::RBracket | K::RBrace))
        {
            continue;
        }
        let group = stack.last().copied().unwrap_or_default();
        if prev.is_some_and(|left| space(left, token, group, layout)) {
            result.push(' ');
        }
        match token.kind {
            K::LParen | K::LBracket | K::LBrace => stack.push(groups[i]),
            K::RParen | K::RBracket | K::RBrace => {
                stack.pop();
            }
            _ => {}
        }
        if token.kind == K::Comma {
            result.push(',');
        } else {
            result.push_str(token.slice);
        }
        prev = Some(token);
    }
    result.push('\n');
    result
}

fn groups(src: &str, tokens: &[Token<'_>], layout: &Layout) -> Vec<Group> {
    let mut groups = vec![Group::default(); tokens.len()];
    let mut stack = Vec::new();
    for (i, t) in tokens.iter().enumerate() {
        match t.kind {
            K::LParen | K::LBracket | K::LBrace => {
                let g = &mut groups[i];
                g.imports = layout.imports.contains(&t.span.start);
                g.multiline = g.imports;
                g.list = layout.lists.contains_key(&t.span.start);
                g.has_comma = layout.lists.get(&t.span.start).copied().unwrap_or_default();
                g.call = layout.calls.contains(&t.span.start);
                g.open_break = layout.open_breaks.contains(&t.span.start);
                g.indent = g.imports
                    || g.open_break
                    || tokens.get(i + 1).is_some_and(|next| {
                        next.kind == K::Comment
                            || src[t.span.end as usize..next.span.start as usize].contains('\n')
                    });
                g.bracket = t.kind == K::LBracket;
                g.alias = i > 0 && tokens[i - 1].kind == K::Tilde;
                stack.push(i);
            }
            K::RParen | K::RBracket | K::RBrace => {
                if let Some(start) = stack.pop() {
                    let g = &mut groups[start];
                    let inner = &tokens[start + 1..i];
                    g.multiline |= !inner.is_empty()
                        && src[tokens[start].span.end as usize..t.span.start as usize]
                            .contains('\n');
                    let close_line =
                        src[tokens[i - 1].span.end as usize..t.span.start as usize].contains('\n');
                    let hug = inner.first().is_some_and(|first| {
                        matches!(first.kind, K::LParen | K::LBracket | K::LBrace)
                    }) && inner.last().is_some_and(|last| {
                        matches!(last.kind, K::RParen | K::RBracket | K::RBrace)
                    });
                    g.close_break = g.imports || (!inner.is_empty() && g.indent && !hug);
                    g.indent |= layout.indents.contains(&tokens[start].span.start);
                    if (g.call || g.list)
                        && (g.close_break || close_line)
                        && let Some(last) = inner.iter().rev().find(|t| t.kind != K::Comment)
                        && last.kind != K::Comma
                    {
                        g.comma_after = Some(last.span.start);
                    }
                }
            }
            _ => {}
        }
    }
    groups
}

fn space(left: Token<'_>, right: Token<'_>, group: Group, layout: &Layout) -> bool {
    let (a, b) = (left.kind, right.kind);
    if b == K::Comment
        || b == K::Colon && layout.spaced_colons.contains(&right.span.start)
        || a == K::Colon && layout.spaced_colons.contains(&left.span.start)
        || a == K::Eq && matches!(b, K::EqEq | K::Match)
    {
        return true;
    }
    if matches!(
        b,
        K::Comma
            | K::Semicolon
            | K::Colon
            | K::Question
            | K::Dot
            | K::Tilde
            | K::RParen
            | K::RBracket
            | K::RBrace
    ) || matches!(a, K::LParen | K::LBracket | K::LBrace | K::Dot | K::Tilde)
    {
        return false;
    }
    if b == K::Bang && !layout.unary.contains(&right.span.start) {
        return false;
    }
    if layout.unary.contains(&left.span.start)
        || layout.postfix.contains(&right.span.start)
        || layout.tight.contains(&left.span.start)
        || layout.tight.contains(&right.span.start)
        || layout.alias.contains(&left.span.start)
        || layout.alias.contains(&right.span.start)
    {
        return false;
    }
    if (a == K::Colon && group.bracket) || (a == K::Comma && group.alias) {
        return false;
    }
    if a == K::Ellipsis && !layout.postfix.contains(&left.span.start) {
        return false;
    }
    if matches!(b, K::LParen | K::LBracket)
        && (a.is_literal() || matches!(a, K::RParen | K::RBracket | K::RBrace | K::Question))
    {
        return false;
    }
    true
}

// An own-line comment separated from the next declaration by a blank
// line, or left at the end of a group, is not a doc comment.
fn leads_decl(src: &str, tokens: &[Token<'_>]) -> bool {
    for pair in tokens.windows(2) {
        let next = pair[1];
        if src[pair[0].span.end as usize..next.span.start as usize]
            .bytes()
            .filter(|b| *b == b'\n')
            .nth(1)
            .is_some()
        {
            return false;
        }
        if next.kind != K::Comment {
            return !matches!(next.kind, K::RBrace | K::RBracket | K::RParen | K::KwImport);
        }
    }
    false
}

fn align(lines: &mut [Line]) {
    let mut start = 0;
    while start < lines.len() {
        let Some((_, count)) = lines[start].value else {
            let mut end = start;
            while let Some(line) = lines.get(end)
                && (start == end || !line.blank_before)
                && line.indent == lines[start].indent
                && line.value.is_none()
                && line.comment.is_some()
            {
                end += 1;
            }
            if end > start + 1 {
                let group = &mut lines[start..end];
                let width = group
                    .iter()
                    .map(|row| row.text[..row.comment.unwrap()].chars().count())
                    .max()
                    .unwrap();
                for row in group {
                    let end = row.comment.unwrap();
                    row.text
                        .insert_str(end, &" ".repeat(width - row.text[..end].chars().count()));
                }
            }
            start = end.max(start + 1);
            continue;
        };
        let mut end = start + 1;
        while let Some(line) = lines.get(end)
            && !line.blank_before
            && line.indent == lines[start].indent
            && line.value.is_some_and(|(_, n)| n == count)
        {
            end += 1;
        }
        if end > start + 1 {
            align_fields(&mut lines[start..end]);
        }
        start = end;
    }
}

fn align_fields(lines: &mut [Line]) {
    let mut label_width = 0;
    let mut value_width = 0;
    let mut attr_width = 0;
    let mut attrs = 0;
    let mut comments = 0;
    for row in lines.iter() {
        let (start, _) = row.value.unwrap();
        label_width = label_width.max(row.text[..start].chars().count());
        if let Some(end) = row.attr.or(row.comment) {
            value_width = value_width.max(row.text[start..end].chars().count());
        }
        attrs += usize::from(row.attr.is_some());
        comments += usize::from(row.comment.is_some());
        if let (Some(attr), Some(comment)) = (row.attr, row.comment) {
            attr_width = attr_width.max(row.text[attr..comment].chars().count());
        }
    }
    for row in lines {
        let (start, _) = row.value.unwrap();
        if let Some(comment) = row.comment {
            let extra = if let Some(attr) = row.attr {
                if comments > 1 {
                    attr_width - row.text[attr..comment].chars().count()
                } else {
                    0
                }
            } else if attrs > 0 {
                if comments > 1 { attr_width.max(1) } else { 1 }
            } else {
                0
            };
            if extra > 0 {
                row.text.insert_str(comment, &" ".repeat(extra));
            }
        }
        if (attrs > 1 || comments > 1)
            && let Some(end) = row.attr.or(row.comment)
        {
            let extra = value_width - row.text[start..end].chars().count();
            if extra > 0 {
                row.text.insert_str(end, &" ".repeat(extra));
            }
        }
        let extra = label_width - row.text[..start].chars().count();
        if extra > 0 {
            row.text.insert_str(start, &" ".repeat(extra));
        }
    }
}

fn number(out: &mut String, text: &str) {
    if text.starts_with('.') {
        out.push('0');
    }
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == 'E'
            && chars
                .peek()
                .is_some_and(|c| matches!(c, '+' | '-' | '0'..='9'))
        {
            out.push('e');
        } else {
            out.push(ch);
        }
        if ch == '.'
            && chars
                .peek()
                .is_none_or(|c| !c.is_ascii_digit() && *c != '_')
        {
            out.push('0');
        }
    }
}

fn multiline_string(out: &mut String, text: &str, depth: usize) {
    let Some((_, last)) = text.rsplit_once('\n') else {
        out.push_str(text);
        return;
    };
    let indent = &last[..last.len() - last.trim_start().len()];
    let mut lines = text.split('\n');
    out.push_str(lines.next().unwrap_or_default());
    for line in lines {
        out.push('\n');
        if !line.is_empty() {
            out.extend(std::iter::repeat_n('\t', depth + 1));
            out.push_str(line.strip_prefix(indent).unwrap_or(line));
        }
    }
}
