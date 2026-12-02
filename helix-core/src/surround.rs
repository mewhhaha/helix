use std::{fmt::Display, iter};

use crate::{
    graphemes::next_grapheme_boundary,
    match_brackets::{
        self, find_matching_bracket, find_matching_bracket_fuzzy, get_pair, is_close_bracket,
        is_open_bracket,
    },
    movement::Direction,
    search,
    tree_sitter::Node,
    Range, Selection, Syntax,
};
use ropey::RopeSlice;

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    PairNotFound,
    CursorOverlap,
    RangeExceedsText,
    CursorOnAmbiguousPair,
}

impl Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match *self {
            Error::PairNotFound => "Surround pair not found around all cursors",
            Error::CursorOverlap => "Cursors overlap for a single surround pair range",
            Error::RangeExceedsText => "Cursor range exceeds text length",
            Error::CursorOnAmbiguousPair => "Cursor on ambiguous surround pair",
        })
    }
}

type Result<T> = std::result::Result<T, Error>;

/// Finds the position of surround pairs of any [`crate::match_brackets::PAIRS`]
/// using tree-sitter when possible.
///
/// # Returns
///
/// Tuple `(anchor, head)`, meaning it is not always ordered.
pub fn find_nth_closest_pairs_pos(
    syntax: Option<&Syntax>,
    text: RopeSlice,
    range: Range,
    skip: usize,
) -> Result<(usize, usize)> {
    match syntax {
        Some(syntax) => find_nth_closest_pairs_ts(syntax, text, range, skip),
        None => find_nth_closest_pairs_plain(text, range, skip),
    }
}

fn find_nth_closest_pairs_ts(
    syntax: &Syntax,
    text: RopeSlice,
    range: Range,
    mut skip: usize,
) -> Result<(usize, usize)> {
    let mut opening = range.from();
    // We want to expand the selection if we are already on the found pair,
    // otherwise we would need to subtract "-1" from "range.to()".
    let mut closing = range.to();

    while skip > 0 {
        closing = find_matching_bracket_fuzzy(syntax, text, closing).ok_or(Error::PairNotFound)?;
        opening = find_matching_bracket(syntax, text, closing).ok_or(Error::PairNotFound)?;
        // If we're already on a closing bracket "find_matching_bracket_fuzzy" will return
        // the position of the opening bracket.
        if closing < opening {
            (opening, closing) = (closing, opening);
        }

        // In case found brackets are partially inside current selection.
        if range.from() < opening || closing < range.to() - 1 {
            closing = next_grapheme_boundary(text, closing);
        } else {
            skip -= 1;
            if skip != 0 {
                closing = next_grapheme_boundary(text, closing);
            }
        }
    }

    // Keep the original direction.
    if let Direction::Forward = range.direction() {
        Ok((opening, closing))
    } else {
        Ok((closing, opening))
    }
}

fn find_nth_closest_pairs_plain(
    text: RopeSlice,
    range: Range,
    mut skip: usize,
) -> Result<(usize, usize)> {
    let mut stack = Vec::with_capacity(2);
    let pos = range.from();
    let mut close_pos = pos.saturating_sub(1);

    for ch in text.chars_at(pos) {
        close_pos += 1;

        if is_open_bracket(ch) {
            // Track open pairs encountered so that we can step over
            // the corresponding close pairs that will come up further
            // down the loop. We want to find a lone close pair whose
            // open pair is before the cursor position.
            stack.push(ch);
            continue;
        }

        if !is_close_bracket(ch) {
            // We don't care if this character isn't a brace pair item,
            // so short circuit here.
            continue;
        }

        let (open, close) = get_pair(ch);

        if stack.last() == Some(&open) {
            // If we are encountering the closing pair for an opener
            // we just found while traversing, then its inside the
            // selection and should be skipped over.
            stack.pop();
            continue;
        }

        match find_nth_open_pair(text, open, close, close_pos, 1) {
            // Before we accept this pair, we want to ensure that the
            // pair encloses the range rather than just the cursor.
            Some(open_pos)
                if open_pos <= pos.saturating_add(1)
                    && close_pos >= range.to().saturating_sub(1) =>
            {
                // Since we have special conditions for when to
                // accept, we can't just pass the skip parameter on
                // through to the find_nth_*_pair methods, so we
                // track skips manually here.
                if skip > 1 {
                    skip -= 1;
                    continue;
                }

                return match range.direction() {
                    Direction::Forward => Ok((open_pos, close_pos)),
                    Direction::Backward => Ok((close_pos, open_pos)),
                };
            }
            _ => continue,
        }
    }

    Err(Error::PairNotFound)
}

/// Find the position of surround pairs of `ch` which can be either a closing
/// or opening pair. `n` will skip n - 1 pairs (eg. n=2 will discard (only)
/// the first pair found and keep looking)
pub fn find_nth_pairs_pos(
    syntax: Option<&Syntax>,
    text: RopeSlice,
    ch: char,
    range: Range,
    n: usize,
) -> Result<(usize, usize)> {
    if text.len_chars() < 2 {
        return Err(Error::PairNotFound);
    }
    if range.to() >= text.len_chars() {
        return Err(Error::RangeExceedsText);
    }

    let (open, close) = get_pair(ch);
    let pos = range.cursor(text);

    if match_brackets::PAIRS.contains(&(open, close)) {
        if let Some(pair) =
            syntax.and_then(|syntax| find_structural_pair(syntax, text, pos, open, close, n))
        {
            return pair.map(|(left, right)| match range.direction() {
                Direction::Forward => (left, right),
                Direction::Backward => (right, left),
            });
        }
    }

    let (open, close) = if open == close {
        if Some(open) == text.get_char(pos) {
            // Cursor is directly on match character for which the opening and closing pairs are the same. For instance: ", ', `
            //
            // This is potentially ambiguous, because there's no way to know which side of the char we should be searching on.
            syntax
                .map_or_else(
                    || match_brackets::find_matching_bracket_plaintext(text.slice(..), pos),
                    |syntax| {
                        match_brackets::find_matching_bracket_fuzzy(syntax, text.slice(..), pos)
                    },
                )
                .map(|matching_pair_pos| {
                    if matching_pair_pos > pos {
                        (Some(pos), Some(matching_pair_pos))
                    } else {
                        (Some(matching_pair_pos), Some(pos))
                    }
                })
                .ok_or(Error::CursorOnAmbiguousPair)?
        } else {
            (
                search::find_nth_char(n, text, open, pos, Direction::Backward),
                search::find_nth_char(n, text, close, pos, Direction::Forward),
            )
        }
    } else {
        (
            find_nth_open_pair(text, open, close, pos, n),
            find_nth_close_pair(text, open, close, pos, n),
        )
    };

    // preserve original direction
    match range.direction() {
        Direction::Forward => Option::zip(open, close).ok_or(Error::PairNotFound),
        Direction::Backward => Option::zip(close, open).ok_or(Error::PairNotFound),
    }
}

// None allows a text search when the grammar has no enclosing pair of this kind.
// Once a structural pair is found, a count must only step through structural pairs.
fn find_structural_pair(
    syntax: &Syntax,
    text: RopeSlice,
    pos: usize,
    open: char,
    close: char,
    n: usize,
) -> Option<Result<(usize, usize)>> {
    const SIBLING_SCAN_LIMIT: usize = 64;

    let start = text.char_to_byte(pos) as u32;
    let end = text.char_to_byte(pos + 1) as u32;
    let delimiter = |node: &Node<'_>, ch: char, allow_named_leaf: bool| {
        if (node.is_named() && !(allow_named_leaf && node.child_count() == 0))
            || node.byte_range().len() != ch.len_utf8()
        {
            return None;
        }
        let char_pos = text.try_byte_to_char(node.start_byte() as usize).ok()?;
        (text.get_char(char_pos) == Some(ch)).then_some(char_pos)
    };
    let enclosing = |left, right| (left <= pos && pos <= right).then_some((left, right));

    let scan_siblings = |node: Option<Node<'_>>, forward: bool| -> Option<usize> {
        let advance = if forward {
            Node::next_sibling
        } else {
            Node::prev_sibling
        };
        let (nest, target) = if forward {
            (open, close)
        } else {
            (close, open)
        };
        let mut depth = 0usize;
        iter::successors(node, advance)
            .take(SIBLING_SCAN_LIMIT)
            .find_map(|sibling| {
                if let Some(target_pos) = delimiter(&sibling, target, false) {
                    if depth == 0 {
                        return Some(target_pos);
                    }
                    depth -= 1;
                } else if delimiter(&sibling, nest, false).is_some() {
                    depth += 1;
                }
                None
            })
    };

    let sibling_pair = |parent: &Node<'_>, child: Option<&Node<'_>>| -> Option<(usize, usize)> {
        if open == close {
            return None;
        }
        let (left_start, right_start) = match child {
            Some(child) => {
                if let Some(left) = delimiter(child, open, false) {
                    let right = scan_siblings(child.next_sibling(), true)?;
                    return enclosing(left, right);
                }
                if let Some(right) = delimiter(child, close, false) {
                    let left = scan_siblings(child.prev_sibling(), false)?;
                    return enclosing(left, right);
                }
                (child.prev_sibling(), child.next_sibling())
            }
            None => {
                // Cursor sits on trivia/whitespace directly inside `parent`, between its children.
                let mut cursor = parent.walk();
                cursor.goto_first_child_for_byte(start)?;
                let right_node = cursor.node();
                (right_node.prev_sibling(), Some(right_node))
            }
        };
        let left = scan_siblings(left_start, false)?;
        let right = scan_siblings(right_start, true)?;
        enclosing(left, right)
    };

    let target_count = n.max(1);
    let layers: Vec<_> = syntax.layers_for_byte_range(start, end).collect();
    let mut pairs = Vec::new();
    for layer in layers.into_iter().rev() {
        let Some(tree) = syntax.layer(layer).tree() else {
            continue;
        };
        let Some(mut node) = tree.root_node().descendant_for_byte_range(start, end) else {
            continue;
        };
        let mut child: Option<Node<'_>> = None;
        loop {
            if node.child_count() >= 2 && node.kind() != "ERROR" {
                let candidate = if node.is_named() {
                    node.child(0)
                        .zip(node.child(node.child_count() - 1))
                        .and_then(|(first, last)| {
                            Some((
                                delimiter(&first, open, true)?,
                                delimiter(&last, close, true)?,
                            ))
                        })
                        .and_then(|(left, right)| enclosing(left, right))
                } else {
                    None
                }
                .or_else(|| sibling_pair(&node, child.as_ref()));

                if let Some(pair) = candidate {
                    if !pairs.contains(&pair) {
                        pairs.push(pair);
                        if pairs.len() == target_count {
                            return Some(Ok(pair));
                        }
                    }
                }
            }
            let Some(parent) = node.parent() else {
                break;
            };
            child = Some(node);
            node = parent;
        }
    }

    (!pairs.is_empty()).then_some(Err(Error::PairNotFound))
}

fn find_nth_open_pair(
    text: RopeSlice,
    open: char,
    close: char,
    mut pos: usize,
    n: usize,
) -> Option<usize> {
    if pos >= text.len_chars() {
        return None;
    }

    let mut chars = text.chars_at(pos + 1);

    // Adjusts pos for the first iteration, and handles the case of the
    // cursor being *on* the close character which will get falsely stepped over
    // if not skipped here
    if chars.prev()? == open {
        return Some(pos);
    }

    for _ in 0..n {
        let mut step_over: usize = 0;

        loop {
            let c = chars.prev()?;
            pos = pos.saturating_sub(1);

            // ignore other surround pairs that are enclosed *within* our search scope
            if c == close {
                step_over += 1;
            } else if c == open {
                if step_over == 0 {
                    break;
                }

                step_over = step_over.saturating_sub(1);
            }
        }
    }

    Some(pos)
}

fn find_nth_close_pair(
    text: RopeSlice,
    open: char,
    close: char,
    mut pos: usize,
    n: usize,
) -> Option<usize> {
    if pos >= text.len_chars() {
        return None;
    }

    let mut chars = text.chars_at(pos);

    if chars.next()? == close {
        return Some(pos);
    }

    for _ in 0..n {
        let mut step_over: usize = 0;

        loop {
            let c = chars.next()?;
            pos += 1;

            if c == open {
                step_over += 1;
            } else if c == close {
                if step_over == 0 {
                    break;
                }

                step_over = step_over.saturating_sub(1);
            }
        }
    }

    Some(pos)
}

/// Find position of surround characters around every cursor. Returns None
/// if any positions overlap. Note that the positions are in a flat Vec.
/// Use get_surround_pos().chunks(2) to get matching pairs of surround positions.
/// `ch` can be either closing or opening pair. If `ch` is None, surround pairs
/// are automatically detected around each cursor (note that this may result
/// in them selecting different surround characters for each selection).
pub fn get_surround_pos(
    syntax: Option<&Syntax>,
    text: RopeSlice,
    selection: &Selection,
    ch: Option<char>,
    skip: usize,
) -> Result<Vec<usize>> {
    let mut change_pos = Vec::new();

    for &range in selection {
        let (open_pos, close_pos) = {
            let range_raw = match ch {
                Some(ch) => find_nth_pairs_pos(syntax, text, ch, range, skip)?,
                None => find_nth_closest_pairs_pos(syntax, text, range, skip)?,
            };
            let range = Range::new(range_raw.0, range_raw.1);
            (range.from(), range.to())
        };
        if change_pos.contains(&open_pos) || change_pos.contains(&close_pos) {
            return Err(Error::CursorOverlap);
        }
        // ensure the positions are always paired in the forward direction
        change_pos.extend_from_slice(&[open_pos.min(close_pos), close_pos.max(open_pos)]);
    }
    Ok(change_pos)
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::Range;

    use ropey::Rope;
    use smallvec::SmallVec;

    fn rust_syntax(text: RopeSlice) -> Syntax {
        let loader = crate::config::default_lang_loader();
        let rust = loader.language_for_name("rust").unwrap();
        Syntax::new(text, rust, &loader).unwrap()
    }

    #[test]
    fn explicit_surround_ignores_delimiters_in_strings_and_comments() {
        let source = r#"fn f() { call(")"); call(/* ) */ value); }"#;
        let text = RopeSlice::from(source);
        let syntax = rust_syntax(text);
        let string = source.find('"').unwrap();
        let comment = source.find("/*").unwrap();
        let selection = Selection::new(
            smallvec::smallvec![Range::point(string), Range::point(comment)],
            0,
        );
        let first = source.find("call(").unwrap() + "call".len();
        let second = source.rfind("call(").unwrap() + "call".len();
        let first_close = source.find(");").unwrap();
        let second_close = source.rfind(");").unwrap();

        assert_eq!(
            get_surround_pos(Some(&syntax), text, &selection, Some('('), 1).unwrap(),
            [first, first_close, second, second_close]
        );

        // With no syntax the existing character search still applies.
        assert_eq!(
            find_nth_pairs_pos(None, text, '(', Range::point(string), 1),
            Ok((first, string + 1))
        );
    }

    #[test]
    fn explicit_surround_counts_only_matching_structural_pairs() {
        let source = r#"fn f() { outer([inner(")")]); }"#;
        let text = RopeSlice::from(source);
        let syntax = rust_syntax(text);
        let cursor = Range::point(source.find('"').unwrap());
        let outer = source.find("outer(").unwrap() + "outer".len();
        let outer_close = source.rfind(");").unwrap();
        assert_eq!(
            find_nth_pairs_pos(Some(&syntax), text, ')', cursor, 2),
            Ok((outer, outer_close))
        );
        assert_eq!(
            find_nth_pairs_pos(Some(&syntax), text, '(', cursor, 3),
            Err(Error::PairNotFound)
        );
    }

    #[test]
    fn explicit_surround_falls_back_when_the_grammar_has_no_pair() {
        let source = "// (plain text)\n";
        let text = RopeSlice::from(source);
        let syntax = rust_syntax(text);
        assert_eq!(
            find_nth_pairs_pos(Some(&syntax), text, '(', Range::point(5), 1),
            Ok((3, 14))
        );
    }

    #[test]
    fn explicit_surround_matches_sibling_delimiters() {
        let source = "void f() { for (i = 0; /* ) */ i < 5; i++) {} }";
        let text = RopeSlice::from(source);
        let loader = crate::config::default_lang_loader();
        let c = loader.language_for_name("c").unwrap();
        let syntax = Syntax::new(text, c, &loader).unwrap();
        let expected = Ok((source.find("(i").unwrap(), source.rfind(')').unwrap()));
        for cursor_pos in [
            source.find("/*").unwrap(),
            source.find(") */").unwrap(),
            source.find(" /*").unwrap(),
            source.find("(i").unwrap(),
            source.rfind(')').unwrap(),
        ] {
            assert_eq!(
                find_nth_pairs_pos(Some(&syntax), text, '(', Range::point(cursor_pos), 1),
                expected
            );
        }
    }

    #[test]
    fn explicit_surround_handles_whitespace_and_injections() {
        let source = r#"fn f() { outer(inner( /* ) */ )); foo!(bar(1)); }"#;
        let text = RopeSlice::from(source);
        let syntax = rust_syntax(text);

        let inner_open = source.find("inner(").unwrap() + "inner".len();
        let inner_close = source.find("));").unwrap();
        let space_inside_inner = inner_open + 1;
        assert_eq!(
            find_nth_pairs_pos(
                Some(&syntax),
                text,
                '(',
                Range::point(space_inside_inner),
                1
            ),
            Ok((inner_open, inner_close))
        );

        let macro_open = source.find("foo!(").unwrap() + "foo!".len();
        let macro_close = source.rfind(");").unwrap();
        let one_pos = source.find('1').unwrap();
        assert_eq!(
            find_nth_pairs_pos(Some(&syntax), text, '(', Range::point(one_pos), 2),
            Ok((macro_open, macro_close))
        );
        assert_eq!(
            find_nth_pairs_pos(Some(&syntax), text, '(', Range::point(one_pos), 3),
            Err(Error::PairNotFound)
        );
    }

    #[test]
    fn test_get_surround_pos() {
        #[rustfmt::skip]
        let (doc, selection, expectations) =
            rope_with_selections_and_expectations(
                "(some) (chars)\n(newline)",
                "_ ^  _ _ ^   _\n_    ^  _"
            );

        assert_eq!(
            get_surround_pos(None, doc.slice(..), &selection, Some('('), 1).unwrap(),
            expectations
        );
    }

    #[test]
    fn test_get_surround_pos_bail_different_surround_chars() {
        #[rustfmt::skip]
        let (doc, selection, _) =
            rope_with_selections_and_expectations(
                "[some]\n(chars)xx\n(newline)",
                "  ^   \n  ^      \n         "
            );

        assert_eq!(
            get_surround_pos(None, doc.slice(..), &selection, Some('('), 1),
            Err(Error::PairNotFound)
        );
    }

    #[test]
    fn test_get_surround_pos_bail_overlapping_surround_chars() {
        #[rustfmt::skip]
        let (doc, selection, _) =
            rope_with_selections_and_expectations(
                "[some]\n(chars)xx\n(newline)",
                "      \n       ^ \n      ^  "
            );

        assert_eq!(
            get_surround_pos(None, doc.slice(..), &selection, Some('('), 1),
            Err(Error::PairNotFound) // overlapping surround chars
        );
    }

    #[test]
    fn test_get_surround_pos_bail_cursor_overlap() {
        #[rustfmt::skip]
        let (doc, selection, _) =
            rope_with_selections_and_expectations(
                "[some]\n(chars)xx\n(newline)",
                "  ^^  \n         \n         "
            );

        assert_eq!(
            get_surround_pos(None, doc.slice(..), &selection, Some('['), 1),
            Err(Error::CursorOverlap)
        );
    }

    #[test]
    fn test_find_nth_pairs_pos_quote_success() {
        #[rustfmt::skip]
        let (doc, selection, expectations) =
            rope_with_selections_and_expectations(
                "some 'quoted text' on this 'line'\n'and this one'",
                "     _        ^  _               \n              "
            );

        assert_eq!(2, expectations.len());
        assert_eq!(
            find_nth_pairs_pos(None, doc.slice(..), '\'', selection.primary(), 1)
                .expect("find should succeed"),
            (expectations[0], expectations[1])
        )
    }

    #[test]
    fn test_find_nth_pairs_pos_nested_quote_success() {
        #[rustfmt::skip]
        let (doc, selection, expectations) =
            rope_with_selections_and_expectations(
                "some 'nested 'quoted' text' on this 'line'\n'and this one'",
                "     _           ^        _               \n              "
            );

        assert_eq!(2, expectations.len());
        assert_eq!(
            find_nth_pairs_pos(None, doc.slice(..), '\'', selection.primary(), 2)
                .expect("find should succeed"),
            (expectations[0], expectations[1])
        )
    }

    #[test]
    fn test_find_nth_pairs_pos_inside_quote_ambiguous() {
        #[rustfmt::skip]
        let (doc, selection, _) =
            rope_with_selections_and_expectations(
                "some 'nested 'quoted' text' on this 'line'\n'and this one'",
                "                    ^                     \n              "
            );

        assert_eq!(
            find_nth_pairs_pos(None, doc.slice(..), '\'', selection.primary(), 1),
            Err(Error::CursorOnAmbiguousPair)
        )
    }

    #[test]
    fn test_find_nth_closest_pairs_pos_index_range_panic() {
        #[rustfmt::skip]
        let (doc, selection, _) =
            rope_with_selections_and_expectations(
                "(a)c)",
                "^^^^^"
            );

        assert_eq!(
            find_nth_closest_pairs_pos(None, doc.slice(..), selection.primary(), 1),
            Err(Error::PairNotFound)
        )
    }

    // Create a Rope and a matching Selection using a specification language.
    // ^ is a single-point selection.
    // _ is an expected index. These are returned as a Vec<usize> for use in assertions.
    fn rope_with_selections_and_expectations(
        text: &str,
        spec: &str,
    ) -> (Rope, Selection, Vec<usize>) {
        if text.len() != spec.len() {
            panic!("specification must match text length -- are newlines aligned?");
        }

        let rope = Rope::from(text);

        let selections: SmallVec<[Range; 1]> = spec
            .match_indices('^')
            .map(|(i, _)| Range::point(i))
            .collect();

        let expectations: Vec<usize> = spec.match_indices('_').map(|(i, _)| i).collect();

        (rope, Selection::new(selections, 0), expectations)
    }
}
