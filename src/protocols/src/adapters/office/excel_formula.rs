//! The narrow formula grammar a typed entry may evaluate (#631).
//!
//! Typing a value that starts with `=` as a real Excel formula would let the model write a
//! formula that reaches outside the sheet (HYPERLINK, WEBSERVICE, DDE, named ranges) or calls
//! an add-in. Only arithmetic over cell references and a short list of pure functions is
//! accepted; every other `=` formula is refused before anything is written.

use super::content::parse_a1_cell;

/// The most arguments Excel accepts in one call.
const MAX_ARGS: usize = 255;

/// The functions a formula may call, with the fewest and most arguments each takes.
const FUNCTIONS: [(&str, usize, usize); 7] = [
    ("SUM", 1, MAX_ARGS),
    ("AVERAGE", 1, MAX_ARGS),
    ("MIN", 1, MAX_ARGS),
    ("MAX", 1, MAX_ARGS),
    ("COUNT", 1, MAX_ARGS),
    ("ABS", 1, 1),
    ("ROUND", 2, 2),
];

/// The deepest nesting one formula may use, so a value full of parentheses cannot exhaust the
/// stack.
const MAX_DEPTH: usize = 32;

/// Whether `value` starts with `=` and the whole formula stays inside the arithmetic grammar:
/// cell references (with `$` and `A1:B2` ranges), numbers, whitespace, `+ - * / ^ % ( )` and
/// the whitelisted functions with comma-separated arguments.
pub(super) fn is_safe_formula(value: &str) -> bool {
    let Some(formula) = value.strip_prefix('=') else {
        return false;
    };
    let mut parser = Parser {
        bytes: formula.as_bytes(),
        pos: 0,
        depth: 0,
    };
    parser.expr().is_ok() && {
        parser.skip_whitespace();
        parser.pos == parser.bytes.len()
    }
}

/// Uppercase and drop whitespace so a read-back formula and the proposed one compare equal.
#[cfg_attr(not(windows), allow(dead_code))]
pub(super) fn normalize_formula(value: &str) -> String {
    value
        .chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(char::to_uppercase)
        .collect()
}

/// Whether a checked value is typed without Excel's text marker, so Excel evaluates it.
pub(super) fn enters_as_formula(value: &str) -> bool {
    value.starts_with('=') && is_safe_formula(value)
}

#[derive(Debug)]
struct Refused;

type Parsed = Result<(), Refused>;

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_whitespace(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.pos += 1;
        }
    }

    fn enter(&mut self) -> Parsed {
        if self.depth >= MAX_DEPTH {
            return Err(Refused);
        }
        self.depth += 1;
        Ok(())
    }

    fn expr(&mut self) -> Parsed {
        self.term()?;
        loop {
            self.skip_whitespace();
            match self.peek() {
                Some(b'+' | b'-') => {
                    self.pos += 1;
                    self.term()?;
                }
                _ => return Ok(()),
            }
        }
    }

    fn term(&mut self) -> Parsed {
        self.power()?;
        loop {
            self.skip_whitespace();
            match self.peek() {
                Some(b'*' | b'/') => {
                    self.pos += 1;
                    self.power()?;
                }
                _ => return Ok(()),
            }
        }
    }

    fn power(&mut self) -> Parsed {
        self.unary()?;
        loop {
            self.skip_whitespace();
            if self.peek() == Some(b'^') {
                self.pos += 1;
                self.unary()?;
            } else {
                return Ok(());
            }
        }
    }

    fn unary(&mut self) -> Parsed {
        self.skip_whitespace();
        match self.peek() {
            Some(b'+' | b'-') => {
                self.enter()?;
                self.pos += 1;
                let result = self.unary();
                self.depth -= 1;
                result
            }
            _ => self.postfix(),
        }
    }

    fn postfix(&mut self) -> Parsed {
        self.primary()?;
        loop {
            self.skip_whitespace();
            if self.peek() == Some(b'%') {
                self.pos += 1;
            } else {
                return Ok(());
            }
        }
    }

    fn primary(&mut self) -> Parsed {
        self.skip_whitespace();
        let Some(byte) = self.peek() else {
            return Err(Refused);
        };
        if byte == b'(' {
            self.enter()?;
            self.pos += 1;
            self.expr()?;
            self.skip_whitespace();
            if self.peek() != Some(b')') {
                return Err(Refused);
            }
            self.pos += 1;
            self.depth -= 1;
            return Ok(());
        }
        if byte.is_ascii_digit() || byte == b'.' {
            return self.number();
        }
        if byte == b'$' || byte.is_ascii_alphabetic() {
            return self.name_or_ref();
        }
        Err(Refused)
    }

    fn number(&mut self) -> Parsed {
        let mut digits = 0;
        while self.peek().is_some_and(|b| b.is_ascii_digit()) {
            self.pos += 1;
            digits += 1;
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                self.pos += 1;
                digits += 1;
            }
        }
        if digits == 0 {
            return Err(Refused);
        }
        // A number touching a letter, a second dot or `$` is not one number (`1A`, `1.2.3`).
        if self
            .peek()
            .is_some_and(|b| b == b'.' || b == b'$' || b.is_ascii_alphabetic())
        {
            return Err(Refused);
        }
        Ok(())
    }

    fn name_or_ref(&mut self) -> Parsed {
        let start = self.pos;
        let leading_dollar = self.peek() == Some(b'$');
        if leading_dollar {
            self.pos += 1;
        }
        let letters_start = self.pos;
        while self.peek().is_some_and(|b| b.is_ascii_alphabetic()) {
            self.pos += 1;
        }
        if self.pos == letters_start {
            return Err(Refused);
        }
        let letters_end = self.pos;
        let had_dollar = self.peek() == Some(b'$');
        if had_dollar {
            self.pos += 1;
        }
        let digits_start = self.pos;
        while self.peek().is_some_and(|b| b.is_ascii_digit()) {
            self.pos += 1;
        }
        let has_digits = self.pos > digits_start;
        if has_digits {
            let cell = std::str::from_utf8(&self.bytes[start..self.pos]).map_err(|_| Refused)?;
            if parse_a1_cell(cell).is_none() {
                return Err(Refused);
            }
            self.skip_whitespace();
            if self.peek() == Some(b':') {
                self.pos += 1;
                self.skip_whitespace();
                let second_start = self.pos;
                if self.peek() == Some(b'$') {
                    self.pos += 1;
                }
                let second_letters = self.pos;
                while self.peek().is_some_and(|b| b.is_ascii_alphabetic()) {
                    self.pos += 1;
                }
                if self.pos == second_letters {
                    return Err(Refused);
                }
                if self.peek() == Some(b'$') {
                    self.pos += 1;
                }
                let second_digits = self.pos;
                while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                    self.pos += 1;
                }
                if self.pos == second_digits {
                    return Err(Refused);
                }
                let second = std::str::from_utf8(&self.bytes[second_start..self.pos])
                    .map_err(|_| Refused)?;
                if parse_a1_cell(second).is_none() {
                    return Err(Refused);
                }
            }
            // A reference touching a letter or a call is not a complete reference.
            if self
                .peek()
                .is_some_and(|b| b == b'(' || b.is_ascii_alphabetic())
            {
                return Err(Refused);
            }
            return Ok(());
        }
        // A bare name is only valid as a whitelisted function followed by its argument list; a
        // `$` beside the letters makes it neither a reference nor a function.
        if leading_dollar || had_dollar || self.peek() == Some(b'$') {
            return Err(Refused);
        }
        let name = std::str::from_utf8(&self.bytes[letters_start..letters_end])
            .map_err(|_| Refused)?
            .to_ascii_uppercase();
        let Some(&(_, min_args, max_args)) =
            FUNCTIONS.iter().find(|(function, ..)| *function == name)
        else {
            return Err(Refused);
        };
        self.skip_whitespace();
        if self.peek() != Some(b'(') {
            return Err(Refused);
        }
        self.pos += 1;
        self.enter()?;
        let mut args = 0usize;
        self.skip_whitespace();
        if self.peek() == Some(b')') {
            self.pos += 1;
            self.depth -= 1;
        } else {
            loop {
                let parsed = self.expr();
                if parsed.is_err() {
                    self.depth -= 1;
                }
                parsed?;
                args += 1;
                self.skip_whitespace();
                match self.peek() {
                    Some(b',') => {
                        self.pos += 1;
                    }
                    Some(b')') => {
                        self.pos += 1;
                        self.depth -= 1;
                        break;
                    }
                    _ => {
                        self.depth -= 1;
                        return Err(Refused);
                    }
                }
            }
        }
        if args < min_args || args > max_args {
            return Err(Refused);
        }
        if self.peek().is_some_and(|b| b.is_ascii_alphanumeric()) {
            return Err(Refused);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn references_numbers_arithmetic_and_listed_functions_are_accepted() {
        for value in [
            "=A1",
            "=a1",
            "=$A$1",
            "=A$1+$B2",
            "=A1+B1*2",
            "=(A1+B1)/2",
            "=A1^2",
            "=-A1",
            "=+A1",
            "=50%",
            "=1+2",
            "=sum(a1:b2)*2",
            "=$A$1:$B$2",
            "=SUM(A1:A2)",
            "=AVERAGE(A1:A10, B1)",
            "=MIN(A1:A2, 3)",
            "=MAX(1, 2)",
            "=COUNT(A1:A5)",
            "=ROUND(A1, 2)",
            "=ABS(-A1)",
            "=  SUM( A1 : A2 ) ",
            "=SUM(A1:A2)/COUNT(A1:A2)",
            "=----5",
        ] {
            assert!(is_safe_formula(value), "{value:?}");
            assert!(enters_as_formula(value), "{value:?}");
        }
    }

    #[test]
    fn anything_outside_the_grammar_is_refused() {
        for value in [
            "=",
            "=1+",
            "=SUM()",
            "=ROUND(A1)",
            "=SUM(A1",
            "=SUM(A1,)",
            "=ABS(A1, 2)",
            "=ROUND(A1, 2, 3)",
            "=TODAY()",
            "=IF(A1>0,1,2)",
            "=A1=1",
            "=A1&\"x\"",
            "=\"text\"",
            "=HYPERLINK(\"http://example.com\")",
            "=Sheet2!A1",
            "=A:A",
            "=1:1",
            "=A1:B2:C3",
            "=TRUE",
            "=$SUM(A1)",
            "=1E3",
            "=1A",
            "=A1 B1",
            "=SUM(A1)2",
            "=SUM(A1)(2)",
            "A1+B1",
            "",
        ] {
            assert!(!is_safe_formula(value), "{value:?}");
        }
        let deep = format!(
            "={}1{}",
            "(".repeat(MAX_DEPTH + 2),
            ")".repeat(MAX_DEPTH + 2)
        );
        assert!(!is_safe_formula(&deep), "deep nesting is bounded");
        let at_cap = format!("=SUM({})", vec!["1"; MAX_ARGS].join(","));
        assert!(is_safe_formula(&at_cap), "255 arguments are accepted");
        let over_cap = format!("=SUM({})", vec!["1"; MAX_ARGS + 1].join(","));
        assert!(!is_safe_formula(&over_cap), "256 arguments are refused");
    }

    #[test]
    fn a_read_back_formula_compares_without_case_or_spacing() {
        assert_eq!(normalize_formula("= sum( a1 : b2 ) + 1"), "=SUM(A1:B2)+1");
    }
}
