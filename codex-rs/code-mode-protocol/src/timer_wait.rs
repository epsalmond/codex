//! Recognizes standalone JavaScript timer-wait cells (such as
//! `await new Promise(resolve => setTimeout(resolve, 14000))`) so wake-mode Code Mode execution
//! and polling observation can identify pure idle delays without false positives on real code.

/// Returns `true` when `source` (raw JavaScript cell body, without the optional `// @exec:` pragma
/// line) consists solely of one or more standalone timer waits.
pub fn is_standalone_timer_wait(source: &str) -> bool {
    let Some(tokens) = tokenize(source) else {
        return false;
    };
    let mut parser = Parser::new(&tokens);
    let mut count = 0usize;
    loop {
        while parser.eat(Token::Semi) {}
        if parser.is_eof() {
            break;
        }
        if !parser.parse_timer_statement() {
            return false;
        }
        count += 1;
    }
    count > 0
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Token<'a> {
    Ident(&'a str),
    Number,
    LParen,
    RParen,
    LBrace,
    RBrace,
    Comma,
    Semi,
    Dot,
    Arrow,
    Plus,
    Minus,
    Star,
    Slash,
}

fn tokenize(source: &str) -> Option<Vec<Token<'_>>> {
    let bytes = source.as_bytes();
    let mut tokens = Vec::new();
    let mut index = 0;

    while index < bytes.len() {
        let rest = &source[index..];
        let Some(ch) = rest.chars().next() else {
            break;
        };
        if ch.is_whitespace() {
            index += ch.len_utf8();
            continue;
        }
        if rest.starts_with("//") {
            index += 2;
            while index < bytes.len() && bytes[index] != b'\n' {
                index += 1;
            }
            continue;
        }
        if let Some(after_open) = rest.strip_prefix("/*") {
            let end = after_open.find("*/")?;
            index += 2 + end + 2;
            continue;
        }
        if rest.starts_with("=>") {
            tokens.push(Token::Arrow);
            index += 2;
            continue;
        }
        match ch {
            '(' => {
                tokens.push(Token::LParen);
                index += 1;
            }
            ')' => {
                tokens.push(Token::RParen);
                index += 1;
            }
            '{' => {
                tokens.push(Token::LBrace);
                index += 1;
            }
            '}' => {
                tokens.push(Token::RBrace);
                index += 1;
            }
            ',' => {
                tokens.push(Token::Comma);
                index += 1;
            }
            ';' => {
                tokens.push(Token::Semi);
                index += 1;
            }
            '+' => {
                tokens.push(Token::Plus);
                index += 1;
            }
            '-' => {
                tokens.push(Token::Minus);
                index += 1;
            }
            '*' => {
                tokens.push(Token::Star);
                index += 1;
            }
            '/' => {
                tokens.push(Token::Slash);
                index += 1;
            }
            '.' => {
                if bytes.get(index + 1).is_some_and(u8::is_ascii_digit) {
                    index = consume_number(bytes, index)?;
                    tokens.push(Token::Number);
                } else {
                    tokens.push(Token::Dot);
                    index += 1;
                }
            }
            c if c.is_ascii_digit() => {
                index = consume_number(bytes, index)?;
                tokens.push(Token::Number);
            }
            c if is_ident_start(c) => {
                let start = index;
                index += 1;
                while index < bytes.len() && is_ident_continue(bytes[index] as char) {
                    index += 1;
                }
                tokens.push(Token::Ident(&source[start..index]));
            }
            _ => return None,
        }
    }

    Some(tokens)
}

fn is_ident_start(ch: char) -> bool {
    ch.is_ascii_alphabetic() || ch == '_' || ch == '$'
}

fn is_ident_continue(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_' || ch == '$'
}

fn consume_number(bytes: &[u8], start: usize) -> Option<usize> {
    let mut index = start;
    let mut saw_digit = false;
    while index < bytes.len() && (bytes[index].is_ascii_digit() || bytes[index] == b'_') {
        if bytes[index].is_ascii_digit() {
            saw_digit = true;
        }
        index += 1;
    }
    if index < bytes.len() && bytes[index] == b'.' {
        index += 1;
        while index < bytes.len() && (bytes[index].is_ascii_digit() || bytes[index] == b'_') {
            if bytes[index].is_ascii_digit() {
                saw_digit = true;
            }
            index += 1;
        }
    }
    if !saw_digit {
        return None;
    }
    if index < bytes.len() && matches!(bytes[index], b'e' | b'E') {
        index += 1;
        if index < bytes.len() && matches!(bytes[index], b'+' | b'-') {
            index += 1;
        }
        let mut saw_exp_digit = false;
        while index < bytes.len() && (bytes[index].is_ascii_digit() || bytes[index] == b'_') {
            if bytes[index].is_ascii_digit() {
                saw_exp_digit = true;
            }
            index += 1;
        }
        if !saw_exp_digit {
            return None;
        }
    }
    // Reject trailing identifier characters like `12abc`.
    if index < bytes.len() && is_ident_continue(bytes[index] as char) {
        return None;
    }
    Some(index)
}

struct Parser<'a> {
    tokens: &'a [Token<'a>],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn new(tokens: &'a [Token<'a>]) -> Self {
        Self { tokens, pos: 0 }
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.tokens.len()
    }

    fn peek(&self) -> Option<Token<'a>> {
        self.tokens.get(self.pos).copied()
    }

    fn next(&mut self) -> Option<Token<'a>> {
        let token = self.peek()?;
        self.pos += 1;
        Some(token)
    }

    fn eat(&mut self, expected: Token<'a>) -> bool {
        if self.peek() == Some(expected) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn eat_ident(&mut self, expected: &str) -> bool {
        if self.peek() == Some(Token::Ident(expected)) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn next_ident(&mut self) -> Option<&'a str> {
        match self.peek() {
            Some(Token::Ident(name)) => {
                self.pos += 1;
                Some(name)
            }
            _ => None,
        }
    }

    fn parse_timer_statement(&mut self) -> bool {
        let _ = self.eat_ident("return") || self.eat_ident("void");
        self.parse_timer_expr()
    }

    fn parse_timer_expr(&mut self) -> bool {
        if self.eat(Token::LParen) {
            return self.parse_timer_expr() && self.eat(Token::RParen);
        }
        let saved = self.pos;
        if self.parse_promise_timer_expr() {
            return true;
        }
        self.pos = saved;
        let _ = self.eat_ident("await");
        self.parse_set_timeout_call(/*resolve_ident*/ None)
    }

    fn parse_promise_timer_expr(&mut self) -> bool {
        let _ = self.eat_ident("await");
        if !self.eat_ident("new") || !self.eat_ident("Promise") || !self.eat(Token::LParen) {
            return false;
        }
        if !self.parse_promise_executor() {
            return false;
        }
        let _ = self.eat(Token::Comma);
        self.eat(Token::RParen)
    }

    fn parse_promise_executor(&mut self) -> bool {
        if self.eat_ident("function") {
            let _optional_name = self.next_ident();
            let Some(resolve_ident) = self.parse_parenthesized_executor_params() else {
                return false;
            };
            return self.parse_executor_block(resolve_ident);
        }

        let resolve_ident = if self.peek() == Some(Token::LParen) {
            let Some(ident) = self.parse_parenthesized_executor_params() else {
                return false;
            };
            ident
        } else {
            let Some(ident) = self.next_ident() else {
                return false;
            };
            ident
        };

        if !self.eat(Token::Arrow) {
            return false;
        }

        if self.peek() == Some(Token::LBrace) {
            self.parse_executor_block(resolve_ident)
        } else {
            let _ = self.eat_ident("void");
            self.parse_set_timeout_call(Some(resolve_ident))
        }
    }

    fn parse_parenthesized_executor_params(&mut self) -> Option<&'a str> {
        if !self.eat(Token::LParen) {
            return None;
        }
        let resolve_ident = self.next_ident()?;
        if self.eat(Token::Comma) {
            // Optional second `reject` parameter or trailing comma.
            if self.peek() != Some(Token::RParen) {
                let _reject = self.next_ident()?;
                let _ = self.eat(Token::Comma);
            }
        }
        self.eat(Token::RParen).then_some(resolve_ident)
    }

    fn parse_executor_block(&mut self, resolve_ident: &'a str) -> bool {
        if !self.eat(Token::LBrace) {
            return false;
        }
        let _ = self.eat_ident("return") || self.eat_ident("void");
        if !self.parse_set_timeout_call(Some(resolve_ident)) {
            return false;
        }
        while self.eat(Token::Semi) {}
        self.eat(Token::RBrace)
    }

    fn parse_set_timeout_call(&mut self, resolve_ident: Option<&'a str>) -> bool {
        if self.eat(Token::LParen) {
            return self.parse_set_timeout_call(resolve_ident) && self.eat(Token::RParen);
        }
        let saved = self.pos;
        if (self.eat_ident("globalThis") || self.eat_ident("window") || self.eat_ident("self"))
            && !self.eat(Token::Dot)
        {
            self.pos = saved;
            return false;
        }
        if !self.eat_ident("setTimeout") || !self.eat(Token::LParen) {
            return false;
        }
        if !self.parse_timer_callback(resolve_ident) {
            return false;
        }
        if !self.eat(Token::Comma) {
            return false;
        }
        if !self.parse_numeric_expr() {
            return false;
        }
        let _ = self.eat(Token::Comma);
        self.eat(Token::RParen)
    }

    fn parse_timer_callback(&mut self, resolve_ident: Option<&'a str>) -> bool {
        match resolve_ident {
            Some(resolve) => {
                if self.eat_ident(resolve) {
                    return true;
                }
                if self.eat_ident("function") {
                    let _optional_name = self.next_ident();
                    if !self.eat(Token::LParen) || !self.eat(Token::RParen) {
                        return false;
                    }
                    return self.parse_resolve_block(resolve);
                }
                if self.eat(Token::LParen) && self.eat(Token::RParen) && self.eat(Token::Arrow) {
                    if self.peek() == Some(Token::LBrace) {
                        return self.parse_resolve_block(resolve);
                    }
                    let _ = self.eat_ident("void");
                    return self.parse_resolve_call(resolve);
                }
                false
            }
            None => {
                if self.eat_ident("function") {
                    let _optional_name = self.next_ident();
                    if !self.eat(Token::LParen) || !self.eat(Token::RParen) {
                        return false;
                    }
                    return self.parse_empty_block();
                }
                if self.eat(Token::LParen) && self.eat(Token::RParen) && self.eat(Token::Arrow) {
                    if self.peek() == Some(Token::LBrace) {
                        return self.parse_empty_block();
                    }
                    if self.eat_ident("undefined") || self.eat_ident("null") {
                        return true;
                    }
                    if self.eat_ident("void") {
                        return self.eat(Token::Number);
                    }
                }
                false
            }
        }
    }

    fn parse_resolve_block(&mut self, resolve: &str) -> bool {
        if !self.eat(Token::LBrace) {
            return false;
        }
        let _ = self.eat_ident("return") || self.eat_ident("void");
        if !self.parse_resolve_call(resolve) {
            return false;
        }
        while self.eat(Token::Semi) {}
        self.eat(Token::RBrace)
    }

    fn parse_resolve_call(&mut self, resolve: &str) -> bool {
        self.eat_ident(resolve) && self.eat(Token::LParen) && self.eat(Token::RParen)
    }

    fn parse_empty_block(&mut self) -> bool {
        if !self.eat(Token::LBrace) {
            return false;
        }
        while self.eat(Token::Semi) {}
        self.eat(Token::RBrace)
    }

    fn parse_numeric_expr(&mut self) -> bool {
        if !self.parse_numeric_term() {
            return false;
        }
        while matches!(self.peek(), Some(Token::Plus | Token::Minus)) {
            self.next();
            if !self.parse_numeric_term() {
                return false;
            }
        }
        true
    }

    fn parse_numeric_term(&mut self) -> bool {
        if !self.parse_numeric_factor() {
            return false;
        }
        while matches!(self.peek(), Some(Token::Star | Token::Slash)) {
            self.next();
            if !self.parse_numeric_factor() {
                return false;
            }
        }
        true
    }

    fn parse_numeric_factor(&mut self) -> bool {
        if matches!(self.peek(), Some(Token::Plus | Token::Minus)) {
            self.next();
            return self.parse_numeric_factor();
        }
        if self.eat(Token::LParen) {
            return self.parse_numeric_expr() && self.eat(Token::RParen);
        }
        self.eat(Token::Number)
    }
}

#[cfg(test)]
#[path = "timer_wait_tests.rs"]
mod tests;
