use std::fmt::Write;

use super::{Options, layout::Layout};
use crate::{Token, TokenKind as K};

#[derive(Default)]
struct Line {
    indent: usize,
    text: String,
    blank_before: bool,
    // Byte offset of the space before the RHS and the number of chained labels.
    value: Option<(usize, usize)>,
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
}

pub(super) fn format(
    src: &str,
    raw: &[Token<'_>],
    layout: &Layout,
    options: Options,
    compact: bool,
) -> String {
    // Keep interpolation segments together, including nested strings. Their
    // literal whitespace cannot be inferred from the spacing between tokens.
    let mut tokens = Vec::with_capacity(raw.len());
    let mut end = 0;
    for &token in raw {
        if token.span.start < end || token.kind == K::Eof {
            continue;
        }
        let mut token = token;
        if let Some(&until) = layout.interpolation.get(&token.span.start) {
            token.slice = &src[token.span.start as usize..until as usize];
            token.kind = K::String;
            token.span.end = until;
            end = until;
        }
        tokens.push(token);
    }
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
    // Each explicit continuation lasts through its RHS, including nested
    // groups. A chain of operators at one precedence stays at one indent.
    let mut continuations = Vec::<u32>::new();
    for (i, &token) in tokens.iter().enumerate() {
        let start = token.span.start;
        let next = tokens.get(i + 1);
        let kind = token.kind;
        let group = stack.last().copied().unwrap_or_default();
        let gap = &src[last_end..start as usize];
        let newlines = gap.bytes().filter(|&b| b == b'\n').count();
        let closing = matches!(kind, K::RParen | K::RBracket | K::RBrace);
        let opening = matches!(kind, K::LParen | K::LBracket | K::LBrace);
        let next_line =
            next.is_none_or(|n| src[token.span.end as usize..n.span.start as usize].contains('\n'));
        last_end = token.span.end as usize;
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
            if trailing && !next_line || (next_line || before_comment) && !preserve {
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
            || (group.imports && closing)
        {
            let after_comment = prev.is_some_and(|p| p.kind == K::Comment);
            line.finish(&mut lines);
            paragraph |= newlines > 1 || (is_paragraph && !after_comment);
        }
        if line.text.is_empty() {
            line_start = start;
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
        let multiline = opening && groups[i].multiline;
        if !line.text.is_empty() && prev.is_some_and(|p| space(p, token, group, layout)) {
            if let Some(&(field_start, count)) = layout.values.get(&start)
                && field_start == line_start
                && line.value.is_none()
                && !line.text.starts_with("let ")
                && !multiline
                && !token.slice.contains('\n')
                && (options.align || !matches!(kind, K::LBracket | K::LBrace))
            {
                line.value = Some((line.text.len(), count));
            }
            if matches!(kind, K::Comment | K::Attr)
                && line.comment.is_none()
                && !line.text.ends_with(':')
            {
                line.comment = Some(line.text.len());
            }
            line.text.push(' ');
        }
        let text = layout
            .replacements
            .get(&start)
            .map_or(token.slice, String::as_str);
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
            force_break = new.imports && (next_line || !next.is_some_and(|n| n.kind == K::Comment));
            stack.push(new);
        }
        let outer = stack.last().copied().unwrap_or_default();
        if (outer.list && outer.has_comma && !options.remove_list_commas || outer.call)
            && !opening
            && !matches!(kind, K::Comma | K::Comment)
            && next.is_some_and(|n| matches!(n.kind, K::RBracket | K::RParen) && next_line)
        {
            line.text.push(',');
        }
        if kind == K::Comment {
            force_break = true;
        }
        prev = Some(token);
    }
    line.finish(&mut lines);
    align(&mut lines, false);
    align(&mut lines, true);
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
                g.indent = g.imports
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
                    groups[start].multiline |=
                        src[tokens[start].span.end as usize..t.span.start as usize].contains('\n');
                }
            }
            _ => {}
        }
    }
    groups
}

fn space(left: Token<'_>, right: Token<'_>, group: Group, layout: &Layout) -> bool {
    let (a, b) = (left.kind, right.kind);
    if b == K::Comment {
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

fn align(lines: &mut [Line], comments: bool) {
    let cell = |line: &Line| {
        if comments {
            line.comment.map(|pos| (pos, 0))
        } else {
            line.value
        }
    };
    let mut start = 0;
    while start < lines.len() {
        let Some((pos, count)) = cell(&lines[start]) else {
            start += 1;
            continue;
        };
        let mut width = lines[start].text[..pos].chars().count();
        let mut end = start + 1;
        while let Some(line) = lines.get(end) {
            if line.blank_before || line.indent != lines[start].indent {
                break;
            }
            let Some((pos, n)) = cell(line) else {
                if comments && line.value.is_some() {
                    end += 1;
                    continue;
                }
                break;
            };
            if n != count
                || comments
                    && line.text[pos..].starts_with(" @")
                        != lines[start].text[cell(&lines[start]).unwrap().0..].starts_with(" @")
            {
                break;
            }
            width = width.max(line.text[..pos].chars().count());
            end += 1;
        }
        for line in &mut lines[start..end] {
            let Some((pos, _)) = cell(line) else {
                continue;
            };
            let extra = width - line.text[..pos].chars().count();
            if extra > 0 {
                line.text.insert_str(pos, &" ".repeat(extra));
                if let Some(index) = &mut line.comment {
                    *index += extra;
                }
            }
        }
        start = end;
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
