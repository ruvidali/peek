//! A1 notation, the only place tab titles are quoted. `format` always quotes (`'It''s'!A1:B2`),
//! which Google accepts for every title, so there is no "needs quoting?" heuristic to get wrong.

use super::model::{CellRef, Col, Range};
#[cfg(test)]
use super::model::{ParseError, Rect, Row, TabTitle};

/// Google's widest column is `ZZZ`.
#[cfg(test)]
const MAX_COL_LETTERS: usize = 3;

pub fn format(range: &Range) -> String {
    let rect = &range.rect;
    let title = range.tab.as_str().replace('\'', "''");
    let mut out = format!("'{title}'!{}", cell(rect.top_left()));
    if rect.height() > 1 || rect.width() > 1 {
        out.push(':');
        out.push_str(&cell(rect.bottom_right()));
    }
    out
}

pub fn cell(at: CellRef) -> String {
    format!("{}{}", col_letters(at.col), at.row.number())
}

/// Bijective base 26: `Col(0)` is "A", `Col(26)` is "AA".
pub fn col_letters(col: Col) -> String {
    let mut n = u64::from(col.0) + 1;
    let mut letters = Vec::new();
    while n > 0 {
        n -= 1;
        letters.push(char::from(b'A' + (n % 26) as u8));
        n /= 26;
    }
    letters.iter().rev().collect()
}

/// Only tests read A1: no tool or key takes a typed range, the mock Google parses the ranges
/// peek sends, and `format` is checked by round-tripping through here.
#[cfg(test)]
pub fn parse(s: &str) -> Result<Range, ParseError> {
    let err = |reason| ParseError::A1 {
        input: s.to_owned(),
        reason,
    };
    let (title, area) = split_tab(s).map_err(err)?;
    let rect = parse_area(area).map_err(err)?;
    Ok(Range {
        tab: TabTitle::new(title),
        rect,
    })
}

#[cfg(test)]
pub fn parse_cell(s: &str) -> Result<CellRef, ParseError> {
    cell_ref(s).map_err(|reason| ParseError::A1 {
        input: s.to_owned(),
        reason,
    })
}

#[cfg(test)]
fn split_tab(s: &str) -> Result<(String, &str), &'static str> {
    let Some(rest) = s.strip_prefix('\'') else {
        let (title, area) = s.split_once('!').ok_or("missing tab, as in 'Tab'!A1")?;
        if title.is_empty() || !title.chars().all(|c| c.is_alphanumeric() || c == '_') {
            return Err("quote a tab title that is not only letters, digits, or _");
        }
        return Ok((title.to_owned(), area));
    };
    let mut title = String::new();
    let mut chars = rest.char_indices();
    while let Some((i, c)) = chars.next() {
        if c != '\'' {
            title.push(c);
        } else if rest[i + 1..].starts_with('\'') {
            title.push('\'');
            chars.next();
        } else if title.is_empty() {
            return Err("empty tab title");
        } else {
            let area = rest[i + 1..]
                .strip_prefix('!')
                .ok_or("expected ! after the tab title")?;
            return Ok((title, area));
        }
    }
    Err("unterminated quoted tab title")
}

#[cfg(test)]
fn parse_area(s: &str) -> Result<Rect, &'static str> {
    let (from, to) = match s.split_once(':') {
        Some((a, b)) => (cell_ref(a)?, cell_ref(b)?),
        None => (cell_ref(s)?, cell_ref(s)?),
    };
    if to.row < from.row || to.col < from.col {
        return Err("range corners are inverted");
    }
    Rect::new(from, to.row.0 - from.row.0 + 1, to.col.0 - from.col.0 + 1).ok_or("range too large")
}

#[cfg(test)]
fn cell_ref(s: &str) -> Result<CellRef, &'static str> {
    let split = s
        .find(|c: char| !c.is_ascii_alphabetic())
        .unwrap_or(s.len());
    let (letters, digits) = s.split_at(split);
    if letters.is_empty() || letters.len() > MAX_COL_LETTERS {
        return Err("column must be 1 to 3 letters");
    }
    if digits.is_empty() || digits.starts_with('0') || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err("row must be a number from 1");
    }
    let row: u32 = digits.parse().map_err(|_| "row number too large")?;
    let col = letters.bytes().fold(0, |n, b| {
        n * 26 + u32::from(b.to_ascii_uppercase() - b'A') + 1
    });
    Ok(CellRef {
        row: Row(row - 1),
        col: Col(col - 1),
    })
}

#[cfg(test)]
mod tests {
    use super::super::model::{CellRef, Col, Range, Rect, Row, TabTitle};
    use proptest::prelude::*;

    fn range(tab: &str, row: u32, col: u32, height: u32, width: u32) -> Range {
        let at = CellRef {
            row: Row(row),
            col: Col(col),
        };
        Range {
            tab: TabTitle::new(tab),
            rect: Rect::new(at, height, width).unwrap(),
        }
    }

    #[test]
    fn format_always_quotes_and_doubles_inner_quotes() {
        assert_eq!(range("Sheet1", 0, 0, 1, 1).to_string(), "'Sheet1'!A1");
        assert_eq!(range("It's", 1, 1, 2, 2).to_string(), "'It''s'!B2:C3");
        assert_eq!(
            range("Q3 Budget", 0, 0, 200, 6).to_string(),
            "'Q3 Budget'!A1:F200"
        );
        assert_eq!(range("a!b", 0, 3, 5, 1).to_string(), "'a!b'!D1:D5");
    }

    #[test]
    fn column_letters_are_bijective_base_26() {
        for (col, letters) in [
            (0, "A"),
            (25, "Z"),
            (26, "AA"),
            (51, "AZ"),
            (52, "BA"),
            (701, "ZZ"),
            (702, "AAA"),
            (18277, "ZZZ"),
        ] {
            assert_eq!(Col(col).letters(), letters);
        }
    }

    #[test]
    fn parse_accepts_quoted_unquoted_and_lowercase() {
        assert_eq!(
            Range::parse("Sheet1!B2").unwrap(),
            range("Sheet1", 1, 1, 1, 1)
        );
        assert_eq!(
            Range::parse("'It''s'!a1:b2").unwrap(),
            range("It's", 0, 0, 2, 2)
        );
        assert_eq!(
            Range::parse("'Tab!x'!A1").unwrap(),
            range("Tab!x", 0, 0, 1, 1)
        );
        assert_eq!(
            Range::parse("'Ünï cödé'!C3").unwrap(),
            range("Ünï cödé", 2, 2, 1, 1)
        );
        assert_eq!(
            CellRef::parse("AA10").unwrap(),
            CellRef {
                row: Row(9),
                col: Col(26)
            }
        );
    }

    #[test]
    fn parse_rejects_malformed_ranges() {
        for bad in [
            "A1:B2",
            "'Tab'!A0",
            "'Tab'!B2:A1",
            "'Tab'!",
            "''!A1",
            "'Tab!A1",
            "My Tab!A1",
            "'Tab'A1",
            "'Tab'!AAAA1",
            "'Tab'!A1:",
            "'Tab'!1A",
            "'Tab'!A99999999999",
        ] {
            assert!(Range::parse(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    proptest! {
        #[test]
        fn format_round_trips_through_parse(
            tab in "[ -~é漢😀]{1,16}",
            row in 0u32..1_000_000,
            col in 0u32..18_000,
            height in 1u32..1_000,
            width in 1u32..=278,
        ) {
            let r = range(&tab, row, col, height, width);
            prop_assert_eq!(Range::parse(&r.to_string()).unwrap(), r);
        }
    }
}
