use crate::symbols::Symbol;

use super::lexer::{Kind, Token};

pub(super) struct Parser<'a> {
    pub(super) source: &'a str,
    pub(super) tokens: Vec<Token>,
    pub(super) mates: Vec<usize>,
}

#[derive(Clone, Copy)]
pub(super) enum TypeEnd {
    Body,
    Arrow,
}

pub(super) struct Callable {
    pub(super) end: usize,
    pub(super) closings: usize,
    pub(super) elided: bool,
}

impl<'a> Parser<'a> {
    pub(super) fn new(source: &'a str, mut tokens: Vec<Token>) -> Self {
        let mut line = 1;
        let mut at = 0;
        for token in &mut tokens {
            for (offset, c) in source[at..token.start].char_indices() {
                if c == '\n'
                    || matches!(c, '\u{2028}' | '\u{2029}')
                    || (c == '\r' && source.as_bytes().get(at + offset + 1) != Some(&b'\n'))
                {
                    line += 1;
                }
            }
            token.line = line;
            // Include literal contents in line counting before the next token.
            at = token.start;
        }
        let mut mates = vec![tokens.len(); tokens.len()];
        let mut stack = Vec::new();
        for (i, token) in tokens.iter().enumerate() {
            if token.kind != Kind::Punct {
                continue;
            }
            let text = &source[token.start..token.end];
            match text {
                "(" | "[" | "{" => stack.push(i),
                ")" | "]" | "}" => {
                    if let Some(&open) = stack.last() {
                        let left = &source[tokens[open].start..tokens[open].end];
                        if matches!((left, text), ("(", ")") | ("[", "]") | ("{", "}")) {
                            stack.pop();
                            mates[open] = i;
                            mates[i] = open;
                        }
                    }
                }
                _ => {}
            }
        }
        Self {
            source,
            tokens,
            mates,
        }
    }

    pub(super) fn text(&self, i: usize) -> &'a str {
        self.tokens
            .get(i)
            .map_or("", |t| &self.source[t.start..t.end])
    }

    pub(super) fn word(&self, i: usize) -> bool {
        self.tokens.get(i).is_some_and(|t| t.kind == Kind::Word)
    }

    pub(super) fn after_group(&self, i: usize, limit: usize) -> usize {
        self.mates
            .get(i)
            .copied()
            .unwrap_or(limit)
            .saturating_add(1)
            .min(limit)
    }

    pub(super) fn later_line(&self, i: usize) -> bool {
        i > 0 && i < self.tokens.len() && self.tokens[i].line > self.tokens[i - 1].line
    }

    pub(super) fn can_end(&self, i: usize) -> bool {
        self.tokens.get(i).is_some_and(|t| {
            t.kind == Kind::Literal
                || (t.kind == Kind::Word
                    && !matches!(
                        self.text(i),
                        "return"
                            | "throw"
                            | "new"
                            | "yield"
                            | "await"
                            | "typeof"
                            | "void"
                            | "delete"
                            | "in"
                            | "of"
                            | "instanceof"
                            | "extends"
                            | "as"
                            | "satisfies"
                            | "keyof"
                            | "readonly"
                            | "infer"
                            | "abstract"
                            | "unique"
                            | "asserts"
                            | "is"
                            | "const"
                            | "let"
                            | "var"
                            | "type"
                            | "export"
                            | "default"
                            | "declare"
                            | "interface"
                            | "enum"
                            | "class"
                            | "function"
                    ))
                || matches!(self.text(i), ")" | "]" | "}" | ">" | "++" | "--" | "!")
        })
    }

    pub(super) fn new_statement(&self, i: usize) -> bool {
        if !self.later_line(i) || !self.can_end(i - 1) {
            return false;
        }
        if self.declaration_start(i) {
            return true;
        }
        // ASI must not append the next ordinary expression to a type alias.
        // Conversely, calls, indexing, type continuations and binary operators
        // can continue on the next line. Tagged templates can do so as well.
        if self.tokens[i].kind == Kind::Literal {
            return !self.text(i).starts_with('`');
        }
        !matches!(
            self.text(i),
            "." | "?."
                | "("
                | "["
                | "{"
                | "<"
                | ">"
                | "+"
                | "-"
                | "*"
                | "/"
                | "%"
                | "**"
                | "&"
                | "|"
                | "^"
                | "&&"
                | "||"
                | "??"
                | "?"
                | ":"
                | "="
                | "=="
                | "!="
                | "==="
                | "!=="
                | "=>"
                | ","
                | ";"
                | "+="
                | "-="
                | "*="
                | "/="
                | "%="
                | "&="
                | "|="
                | "^="
                | "**="
                | "&&="
                | "||="
                | "??="
                | "as"
                | "satisfies"
                | "instanceof"
                | "in"
                | "of"
                | "extends"
                | "is"
                | "else"
                | "catch"
                | "finally"
        )
    }

    pub(super) fn declaration_start(&self, mut i: usize) -> bool {
        while matches!(
            self.text(i),
            "export" | "default" | "declare" | "abstract" | "async"
        ) {
            i += 1;
        }
        match self.text(i) {
            "interface" | "type" | "enum" | "class" => self.word(i + 1),
            "function" => self.word(i + 1) || matches!(self.text(i + 1), "*" | "(" | "<"),
            "const" | "let" | "var" => self.word(i + 1) || matches!(self.text(i + 1), "{" | "["),
            "import" | "namespace" | "module" => true,
            "@" => true,
            _ => false,
        }
    }

    /// Balanced generic parameters/arguments; braces inside type constraints
    /// are types, never declaration bodies. `=>` is a separate token.
    pub(super) fn angle_end(&self, start: usize, limit: usize) -> Option<usize> {
        if self.text(start) != "<" {
            return None;
        }
        let mut nesting = 0;
        let mut i = start;
        while i < limit {
            match self.text(i) {
                "<" => nesting += 1,
                ">" => {
                    nesting -= 1;
                    if nesting == 0 {
                        return Some(i + 1);
                    }
                }
                "(" | "[" | "{" => {
                    i = self.after_group(i, limit);
                    continue;
                }
                ";" => return None,
                _ => {}
            }
            i += 1;
        }
        None
    }

    pub(super) fn decorators_end(&self, mut i: usize, limit: usize) -> usize {
        while self.text(i) == "@" && i < limit {
            i += 1;
            if self.word(i) {
                i += 1;
                while self.text(i) == "." && self.word(i + 1) {
                    i += 2;
                }
                if self.text(i) == "<" {
                    i = self.angle_end(i, limit).unwrap_or(i);
                }
                if self.text(i) == "(" {
                    i = self.after_group(i, limit);
                }
            } else if self.text(i) == "(" {
                i = self.after_group(i, limit);
            } else {
                break;
            }
        }
        i
    }

    pub(super) fn declaration(&self, start: usize, out: &mut Vec<Symbol>) -> Option<usize> {
        let limit = self.tokens.len();
        let prefix = self.decorators_end(start, limit);
        let mut i = prefix;
        let mut exported = false;
        while matches!(
            self.text(i),
            "export" | "default" | "declare" | "abstract" | "async"
        ) {
            exported |= self.text(i) == "export";
            i += 1;
        }
        if self.text(i) == "const" && self.text(i + 1) == "enum" {
            i += 1;
        }
        match self.text(i) {
            "interface" | "enum" | "class" => {
                let kind = self.text(i);
                if !(self.word(i + 1) || kind == "class" && exported) {
                    return None;
                }
                let body = self.body_start(i + 1, limit)?;
                let close = self.mates[body];
                let end = self.after_group(body, limit);
                let name = if self.word(i + 1) {
                    self.text(i + 1)
                } else {
                    "default"
                };
                let mut symbol = self.symbol((i, prefix, body, end), name.into(), exported);
                if kind != "class" {
                    symbol.signature_hash = symbol.full_hash;
                }
                out.push(symbol);
                if kind == "class" && close < limit {
                    self.class_members(body + 1, close, (name, exported), out);
                }
                Some(end)
            }
            "type" if self.word(i + 1) => {
                let end = self.statement_end(prefix, limit);
                let signature_end = if self.text(end.saturating_sub(1)) == ";" {
                    end - 1
                } else {
                    end
                };
                if self.assignment(i + 2, signature_end).is_some() {
                    out.push(self.symbol(
                        (i, prefix, signature_end, end),
                        self.text(i + 1).into(),
                        exported,
                    ));
                }
                Some(end)
            }
            "function" => {
                let (end, next) = self.function_header(i, limit)?;
                let name_at = i + 1 + usize::from(self.text(i + 1) == "*");
                let name = if self.word(name_at) {
                    self.text(name_at)
                } else {
                    "default"
                };
                let mut symbol = self.symbol((i, prefix, end, next), name.into(), exported);
                if let Some(params_end) = self.parameters(i + 1, limit) {
                    let open = self.mates[params_end - 1];
                    if open < params_end {
                        symbol.overload = Some(self.token_hash(open, params_end));
                    }
                }
                out.push(symbol);
                Some(next)
            }
            "const" if exported => {
                let end = self.statement_end(prefix, limit);
                self.const_bindings(prefix, i, end, out);
                Some(end)
            }
            _ => None,
        }
    }

    pub(super) fn body_start(&self, mut i: usize, limit: usize) -> Option<usize> {
        while i < limit {
            match self.text(i) {
                "{" => return Some(i),
                ";" => return None,
                "(" | "[" => i = self.after_group(i, limit),
                "<" => i = self.angle_end(i, limit)?,
                _ if self.later_line(i) && self.declaration_start(i) => return None,
                _ => i += 1,
            }
        }
        None
    }

    /// Find a body/arrow after a return type without mistaking an object type
    /// (including union, conditional and function return types) for a body.
    pub(super) fn type_end(
        &self,
        mut i: usize,
        limit: usize,
        mode: TypeEnd,
        member: bool,
    ) -> usize {
        let mut operand = true;
        let mut generic_function = false;
        while i < limit {
            if !operand
                && self.later_line(i)
                && (self.declaration_start(i) || (member && self.member_start(i, limit)))
            {
                break;
            }
            match self.text(i) {
                ";" | "," | "=" => break,
                "{" if !operand => break,
                "{" | "[" => {
                    i = self.after_group(i, limit);
                    operand = false;
                    continue;
                }
                "(" => {
                    let end = self.after_group(i, limit);
                    // In an arrow's return annotation a top-level function type
                    // can itself have =>. Parenthesized unions are not params.
                    let function_params = generic_function
                        || end == i + 2
                        || (i + 1..end.saturating_sub(1))
                            .any(|j| matches!(self.text(j), ":" | "," | "..."));
                    if self.text(end) == "=>" && (matches!(mode, TypeEnd::Body) || function_params)
                    {
                        i = end + 1;
                        operand = true;
                    } else {
                        i = end;
                        operand = false;
                    }
                    generic_function = false;
                    continue;
                }
                "<" => {
                    let Some(end) = self.angle_end(i, limit) else {
                        break;
                    };
                    generic_function = operand;
                    i = end;
                    if !generic_function {
                        operand = false;
                    }
                    continue;
                }
                "=>" if matches!(mode, TypeEnd::Arrow) => break,
                "|" | "&" | "?" | ":" | "=>" | "extends" | "is" => operand = true,
                "keyof" | "typeof" | "readonly" | "unique" | "infer" | "new" | "abstract"
                | "asserts" => {}
                _ => operand = false,
            }
            i += 1;
        }
        i
    }

    pub(super) fn parameters(&self, mut i: usize, limit: usize) -> Option<usize> {
        if self.text(i) == "*" {
            i += 1;
        }
        if self.word(i) {
            i += 1;
        }
        if self.text(i) == "<" {
            i = self.angle_end(i, limit)?;
        }
        (self.text(i) == "(").then(|| self.after_group(i, limit))
    }

    pub(super) fn function_header(&self, function: usize, limit: usize) -> Option<(usize, usize)> {
        let params = self.parameters(function + 1, limit)?;
        let end = if self.text(params) == ":" {
            self.type_end(params + 1, limit, TypeEnd::Body, false)
        } else {
            params
        };
        let next = if self.text(end) == "{" {
            self.after_group(end, limit)
        } else if self.text(end) == ";" {
            end + 1
        } else {
            end
        };
        Some((end, next))
    }
}
