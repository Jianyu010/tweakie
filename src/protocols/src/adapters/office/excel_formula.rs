//! The narrow formula grammar a typed entry may evaluate (#631).
//!
//! Typing a value that starts with `=` as a real Excel formula would let the model write a
//! formula that reaches outside the sheet (HYPERLINK, WEBSERVICE, DDE, named ranges) or calls
//! an add-in. Only arithmetic over cell references and a short list of pure functions is
//! accepted; every other `=` formula is refused before anything is written. A range reference is
//! an array value: it is allowed only where an aggregate consumes it, never at the top level, so
//! a dynamic-array result can never spill outside the cell or rectangle being edited.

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

/// One cell reference in a formula, with whether its row and column are absolute (`$`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CellRef {
    pub row: u32,
    pub col: u32,
    pub row_abs: bool,
    pub col_abs: bool,
}

/// One cell or range reference in a formula, as written for the top-left cell of the entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RefRange {
    pub start: CellRef,
    pub end: CellRef,
}

impl RefRange {
    /// The rectangle this reference names after Excel shifts its relative parts for a cell at
    /// the given offset from the formula's top-left cell. `None` when a shifted corner falls
    /// outside the sheet.
    pub(super) fn shifted(&self, row_shift: i64, col_shift: i64) -> Option<(u32, u32, u32, u32)> {
        let row = |value: u32, abs: bool| -> Option<u32> {
            let shifted = if abs {
                i64::from(value)
            } else {
                i64::from(value) + row_shift
            };
            (1..=1_048_576).contains(&shifted).then_some(shifted as u32)
        };
        let col = |value: u32, abs: bool| -> Option<u32> {
            let shifted = if abs {
                i64::from(value)
            } else {
                i64::from(value) + col_shift
            };
            (1..=16_384).contains(&shifted).then_some(shifted as u32)
        };
        let r1 = row(self.start.row, self.start.row_abs)?;
        let r2 = row(self.end.row, self.end.row_abs)?;
        let c1 = col(self.start.col, self.start.col_abs)?;
        let c2 = col(self.end.col, self.end.col_abs)?;
        Some((r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2)))
    }
}

/// Whether `value` starts with `=` and the whole formula stays inside the arithmetic grammar:
/// cell references (with `$` and `A1:B2` ranges), numbers, whitespace, `+ - * / ^ % ( )` and
/// the whitelisted functions with comma-separated arguments. The top-level result must be a
/// scalar, so a range is only consumed inside an aggregate.
pub(super) fn is_safe_formula(value: &str) -> bool {
    formula_references(value).is_some()
}

/// Every cell or range reference in a safe scalar formula, or `None` when the value is not one.
pub(super) fn formula_references(value: &str) -> Option<Vec<RefRange>> {
    let formula = value.strip_prefix('=')?;
    let mut parser = Parser::new(formula);
    let shape = parser.expr().ok()?;
    parser.skip_whitespace();
    if parser.pos != parser.bytes.len() || shape != Shape::Scalar {
        return None;
    }
    Some(parser.references)
}

/// The rectangles a safe formula refers to after Ctrl+Enter shifts its relative parts for a
/// cell at the given offset from the formula's top-left cell.
#[cfg_attr(not(windows), allow(dead_code))]
pub(super) fn shifted_references(
    value: &str,
    row_shift: i64,
    col_shift: i64,
) -> Vec<(u32, u32, u32, u32)> {
    formula_references(value)
        .unwrap_or_default()
        .iter()
        .filter_map(|reference| reference.shifted(row_shift, col_shift))
        .collect()
}

/// Whether any rectangle in `references` overlaps any rectangle in `others`.
#[cfg_attr(not(windows), allow(dead_code))]
pub(super) fn rectangles_intersect(
    references: &[(u32, u32, u32, u32)],
    others: &[(u32, u32, u32, u32)],
) -> bool {
    references.iter().any(|&(r1, c1, r2, c2)| {
        others
            .iter()
            .any(|&(o1, k1, o2, k2)| r1 <= o2 && r2 >= o1 && c1 <= k2 && c2 >= k1)
    })
}

/// The overlap of two rectangles, or `None` when they do not intersect.
#[cfg_attr(not(windows), allow(dead_code))]
pub(super) fn intersect_rectangle(
    first: (u32, u32, u32, u32),
    second: (u32, u32, u32, u32),
) -> Option<(u32, u32, u32, u32)> {
    let top = first.0.max(second.0);
    let left = first.1.max(second.1);
    let bottom = first.2.min(second.2);
    let right = first.3.min(second.3);
    (top <= bottom && left <= right).then_some((top, left, bottom, right))
}

/// The parts of `area` outside `hole`, as non-overlapping rectangles.
#[cfg_attr(not(windows), allow(dead_code))]
pub(super) fn subtract_rectangle(
    area: (u32, u32, u32, u32),
    hole: (u32, u32, u32, u32),
) -> Vec<(u32, u32, u32, u32)> {
    let (top, left, bottom, right) = area;
    let (hole_top, hole_left, hole_bottom, hole_right) = hole;
    if intersect_rectangle(area, hole).is_none() {
        return vec![area];
    }
    let mut parts = Vec::new();
    if top < hole_top {
        parts.push((top, left, hole_top - 1, right));
    }
    if bottom > hole_bottom {
        parts.push((hole_bottom + 1, left, bottom, right));
    }
    let middle_top = top.max(hole_top);
    let middle_bottom = bottom.min(hole_bottom);
    if middle_top <= middle_bottom {
        if left < hole_left {
            parts.push((middle_top, left, middle_bottom, hole_left - 1));
        }
        if right > hole_right {
            parts.push((middle_top, hole_right + 1, middle_bottom, right));
        }
    }
    parts
}

/// Split a rectangle into non-overlapping rectangles of at most `max_cells` cells each.
#[cfg_attr(not(windows), allow(dead_code))]
pub(super) fn tile_rectangle(
    area: (u32, u32, u32, u32),
    max_cells: u64,
) -> Vec<(u32, u32, u32, u32)> {
    let (top, left, bottom, right) = area;
    let width = u64::from(right - left + 1);
    let (column_step, row_step) = if width > max_cells {
        (max_cells as u32, 1u32)
    } else {
        (
            width as u32,
            u32::try_from((max_cells / width).max(1)).unwrap_or(u32::MAX),
        )
    };
    let mut tiles = Vec::new();
    let mut row = top;
    while row <= bottom {
        let row_end = bottom.min(row.saturating_add(row_step - 1));
        let mut col = left;
        while col <= right {
            let col_end = right.min(col.saturating_add(column_step - 1));
            tiles.push((row, col, row_end, col_end));
            if col_end == right {
                break;
            }
            col = col_end + 1;
        }
        if row_end == bottom {
            break;
        }
        row = row_end + 1;
    }
    tiles
}

/// Whether a directed graph has a cycle. `edges[from]` lists the nodes it points to.
pub(super) fn has_cycle(edges: &[Vec<usize>]) -> bool {
    let mut indegree = vec![0usize; edges.len()];
    for targets in edges {
        for &to in targets {
            indegree[to] += 1;
        }
    }
    let mut ready: Vec<usize> = (0..edges.len()).filter(|&i| indegree[i] == 0).collect();
    let mut removed = 0;
    while let Some(node) = ready.pop() {
        removed += 1;
        for &to in &edges[node] {
            indegree[to] -= 1;
            if indegree[to] == 0 {
                ready.push(to);
            }
        }
    }
    removed < edges.len()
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

/// A parsed expression's shape: a range reference is an array, arithmetic propagates it, and
/// the aggregates collapse it back to a scalar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    Scalar,
    Array,
}

impl Shape {
    fn combine(self, other: Self) -> Self {
        if self == Self::Array || other == Self::Array {
            Self::Array
        } else {
            Self::Scalar
        }
    }
}

type Parsed = Result<Shape, Refused>;

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
    references: Vec<RefRange>,
}

impl<'a> Parser<'a> {
    fn new(formula: &'a str) -> Self {
        Self {
            bytes: formula.as_bytes(),
            pos: 0,
            depth: 0,
            references: Vec::new(),
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_whitespace(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.pos += 1;
        }
    }

    fn enter(&mut self) -> Result<(), Refused> {
        if self.depth >= MAX_DEPTH {
            return Err(Refused);
        }
        self.depth += 1;
        Ok(())
    }

    fn expr(&mut self) -> Parsed {
        let mut shape = self.term()?;
        loop {
            self.skip_whitespace();
            match self.peek() {
                Some(b'+' | b'-') => {
                    self.pos += 1;
                    shape = shape.combine(self.term()?);
                }
                _ => return Ok(shape),
            }
        }
    }

    fn term(&mut self) -> Parsed {
        let mut shape = self.power()?;
        loop {
            self.skip_whitespace();
            match self.peek() {
                Some(b'*' | b'/') => {
                    self.pos += 1;
                    shape = shape.combine(self.power()?);
                }
                _ => return Ok(shape),
            }
        }
    }

    fn power(&mut self) -> Parsed {
        let mut shape = self.unary()?;
        loop {
            self.skip_whitespace();
            if self.peek() == Some(b'^') {
                self.pos += 1;
                shape = shape.combine(self.unary()?);
            } else {
                return Ok(shape);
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
        let shape = self.primary()?;
        loop {
            self.skip_whitespace();
            if self.peek() == Some(b'%') {
                self.pos += 1;
            } else {
                return Ok(shape);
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
            let parsed = self.expr();
            if parsed.is_err() {
                self.depth -= 1;
            }
            let shape = parsed?;
            self.skip_whitespace();
            if self.peek() != Some(b')') {
                self.depth -= 1;
                return Err(Refused);
            }
            self.pos += 1;
            self.depth -= 1;
            return Ok(shape);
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
        Ok(Shape::Scalar)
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
            let first = std::str::from_utf8(&self.bytes[start..self.pos]).map_err(|_| Refused)?;
            let first_cell = parse_ref_cell(first).ok_or(Refused)?;
            self.skip_whitespace();
            let (end_cell, array) = if self.peek() == Some(b':') {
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
                let second_cell = parse_ref_cell(second).ok_or(Refused)?;
                (second_cell, true)
            } else {
                (first_cell, false)
            };
            // A reference touching a letter or a call is not a complete reference.
            if self
                .peek()
                .is_some_and(|b| b == b'(' || b.is_ascii_alphabetic())
            {
                return Err(Refused);
            }
            self.references.push(RefRange {
                start: first_cell,
                end: end_cell,
            });
            return Ok(if array { Shape::Array } else { Shape::Scalar });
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
        let mut arg_shape = Shape::Scalar;
        self.skip_whitespace();
        if self.peek() == Some(b')') {
            self.pos += 1;
            self.depth -= 1;
        } else {
            loop {
                let parsed = self.expr();
                let shape = match parsed {
                    Ok(shape) => shape,
                    Err(error) => {
                        self.depth -= 1;
                        return Err(error);
                    }
                };
                arg_shape = arg_shape.combine(shape);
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
        let collapses = matches!(name.as_str(), "SUM" | "AVERAGE" | "MIN" | "MAX" | "COUNT");
        Ok(if collapses { Shape::Scalar } else { arg_shape })
    }
}

fn parse_ref_cell(text: &str) -> Option<CellRef> {
    let (row, col) = parse_a1_cell(text)?;
    let bytes = text.as_bytes();
    let col_abs = bytes.first() == Some(&b'$');
    let row_abs = if col_abs {
        bytes[1..].contains(&b'$')
    } else {
        bytes.contains(&b'$')
    };
    Some(CellRef {
        row,
        col,
        row_abs,
        col_abs,
    })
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
            "=SUM(A1:A2)",
            "=AVERAGE(A1:A10, B1)",
            "=MIN(A1:A2, 3)",
            "=MAX(1, 2)",
            "=COUNT(A1:A5)",
            "=ROUND(A1, 2)",
            "=ABS(-A1)",
            "=  SUM( A1 : A2 ) ",
            "=SUM(A1:A2)/COUNT(A1:A2)",
            "=SUM(A1:B2+1)",
            "=----5",
        ] {
            assert!(is_safe_formula(value), "{value:?}");
            assert!(enters_as_formula(value), "{value:?}");
            assert!(formula_references(value).is_some(), "{value:?}");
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
            // A range is an array and may not be the top-level result or leak through arithmetic.
            "=A1:B2",
            "=$A$1:$B$2",
            "=A1:A2+1",
            "=1+A1:A2",
            "=ABS(A1:A2)",
            "=ROUND(A1:B2, 2)",
            "=SUM(A1:A2)+A3:B4",
            "A1+B1",
            "",
        ] {
            assert!(!is_safe_formula(value), "{value:?}");
            assert!(formula_references(value).is_none(), "{value:?}");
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

    #[test]
    fn has_cycle_finds_cycles_in_a_dependency_graph() {
        assert!(!has_cycle(&[]));
        assert!(!has_cycle(&[vec![1], vec![]]));
        assert!(has_cycle(&[vec![0]]));
        assert!(has_cycle(&[vec![1], vec![0]]));
        // A path into a target cell that does not lead back is not a cycle.
        assert!(!has_cycle(&[vec![1], vec![2], vec![]]));
        assert!(has_cycle(&[vec![1], vec![2], vec![0]]));
    }

    #[test]
    fn shifted_references_and_intersection_drive_the_dependent_check() {
        assert_eq!(shifted_references("=B1", 0, 0), vec![(1, 2, 1, 2)]);
        assert_eq!(shifted_references("=B1", 2, 0), vec![(3, 2, 3, 2)]);
        assert_eq!(shifted_references("=$B$1", 2, 3), vec![(1, 2, 1, 2)]);
        assert!(shifted_references("=TODAY()", 0, 0).is_empty());
        let references = shifted_references("=SUM($A1:B$2)", 1, 1);
        assert!(rectangles_intersect(&references, &[(2, 1, 2, 2)]));
        assert!(rectangles_intersect(&[(2, 1, 2, 2)], &references));
        assert!(!rectangles_intersect(&references, &[(2, 4, 2, 4)]));
        assert!(!rectangles_intersect(&references, &[]));
        assert_eq!(
            intersect_rectangle((1, 1, 5, 5), (3, 4, 6, 8)),
            Some((3, 4, 5, 5))
        );
        assert_eq!(intersect_rectangle((1, 1, 2, 2), (3, 3, 4, 4)), None);
    }

    #[test]
    fn subtracting_a_rectangle_splits_it_around_the_hole() {
        assert_eq!(
            subtract_rectangle((1, 1, 3, 3), (5, 5, 5, 5)),
            vec![(1, 1, 3, 3)]
        );
        assert!(subtract_rectangle((2, 2, 4, 4), (1, 1, 5, 5)).is_empty());
        assert_eq!(
            subtract_rectangle((1, 1, 5, 5), (2, 2, 4, 4)),
            vec![(1, 1, 1, 5), (5, 1, 5, 5), (2, 1, 4, 1), (2, 5, 4, 5),]
        );
        assert_eq!(
            subtract_rectangle((2, 2, 5, 5), (3, 4, 4, 4)),
            vec![(2, 2, 2, 5), (5, 2, 5, 5), (3, 2, 4, 3), (3, 5, 4, 5),]
        );
    }

    #[test]
    fn tiling_splits_a_rectangle_into_bounded_probes() {
        assert_eq!(tile_rectangle((1, 1, 2, 2), 4), vec![(1, 1, 2, 2)]);
        assert_eq!(
            tile_rectangle((1, 1, 5, 1), 2),
            vec![(1, 1, 2, 1), (3, 1, 4, 1), (5, 1, 5, 1)]
        );
        assert_eq!(
            tile_rectangle((1, 1, 2, 5), 2),
            vec![
                (1, 1, 1, 2),
                (1, 3, 1, 4),
                (1, 5, 1, 5),
                (2, 1, 2, 2),
                (2, 3, 2, 4),
                (2, 5, 2, 5),
            ]
        );
    }

    #[test]
    fn formula_references_keep_absolute_flags_and_shift_relative_parts() {
        let references = formula_references("=SUM($A1:B$2)+$C$3").expect("safe formula");
        assert_eq!(references.len(), 2);
        let shifted = references[0].shifted(1, 1).unwrap();
        // $A1 moves down only; B$2 moves right only.
        assert_eq!(shifted, (2, 1, 2, 3));
        assert_eq!(references[1].shifted(5, 5).unwrap(), (3, 3, 3, 3));
        let single = formula_references("=A1+2").expect("safe formula");
        assert_eq!(single[0].shifted(0, 0).unwrap(), (1, 1, 1, 1));
        assert!(single[0].shifted(-10, 0).is_none());
    }
}
