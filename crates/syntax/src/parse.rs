use crate::lower::lower;
use crate::semantics::SemanticIndex;
use ra_ap_syntax::{AstNode, Edition, NodeOrToken, SourceFile, SyntaxKind, SyntaxNode};
use rust_statement_spacing_core::{ByteRange, SourceModel};
use std::collections::HashMap;

/// Lossless syntax tree and its derived source-unit model.
pub struct ParsedSource {
    root: SyntaxNode,
    /// Spacing model; units remain inactive until compiler facts are attached.
    pub model: SourceModel,
}

/// Parses normalized Rust source for the requested edition.
///
/// Without `semantics`, units remain inactive until [`ParsedSource::attach`].
///
/// # Errors
/// Rejects unsupported edition strings and source containing parser errors.
/// Recovery trees are never used as a basis for editing.
pub fn parse_source(
    source: &str,
    edition: &str,
    semantics: Option<&SemanticIndex>,
) -> Result<ParsedSource, String> {
    let root = parse_root(source, edition)?;
    let model = lower(&root, source, semantics);

    return Ok(ParsedSource { root, model });
}

fn parse_root(source: &str, edition: &str) -> Result<SyntaxNode, String> {
    let edition = match edition {
        "2015" => Edition::Edition2015,
        "2018" => Edition::Edition2018,
        "2021" => Edition::Edition2021,
        "2024" => Edition::Edition2024,
        _ => return Err(format!("unsupported Rust edition: {edition}")),
    };

    let parse = SourceFile::parse(source, edition);
    if !parse.errors().is_empty() {
        return Err(format!(
            "source parser rejected this file: {:?}",
            parse.errors()
        ));
    }
    return Ok(parse.tree().syntax().clone());
}

impl ParsedSource {
    /// Syntax ranges suitable for synthetic *structural-only* test anchors.
    pub fn code_ranges(&self) -> Vec<ByteRange> {
        return self
            .model
            .lists
            .iter()
            .flat_map(|list| return list.units.iter().map(|unit| return unit.code_range))
            .collect();
    }

    /// Rebuilds the model using active compiler anchors and resolved facts.
    ///
    /// `source` must be the same normalized text passed to [`parse_source`].
    pub fn attach(&mut self, source: &str, semantics: &SemanticIndex) {
        self.model = lower(&self.root, source, Some(semantics));
    }

    /// Fingerprint of the parsed source, as returned by [`token_fingerprint`].
    pub fn token_fingerprint(&self) -> Vec<(String, String)> {
        return fingerprint(&self.root);
    }

    /// Visits non-whitespace token kind names and text in source order without
    /// allocating an intermediate token vector.
    pub fn visit_tokens(&self, visitor: impl FnMut(&str, &str)) {
        visit_root_tokens(&self.root, visitor);
    }

    /// Checks whether `candidate` parses cleanly for `edition` and has the
    /// exact same non-whitespace token stream as this parsed source.
    ///
    /// # Errors
    /// Rejects unsupported editions and syntax errors in `candidate`.
    pub fn matches_candidate_tokens(&self, candidate: &str, edition: &str) -> Result<bool, String> {
        let other = parse_root(candidate, edition)?;
        return Ok(same_root_tokens(&self.root, &other));
    }
}

/// Returns token kinds and exact text, excluding only whitespace tokens.
/// Literal contents, comments, and macro token interiors are preserved.
///
/// # Errors
/// Rejects unsupported editions and syntax errors as in [`parse_source`].
pub fn token_fingerprint(source: &str, edition: &str) -> Result<Vec<(String, String)>, String> {
    return Ok(fingerprint(&parse_root(source, edition)?));
}

fn fingerprint(root: &SyntaxNode) -> Vec<(String, String)> {
    let mut tokens = Vec::new();
    visit_root_tokens(root, |kind, text| {
        tokens.push((kind.to_owned(), text.to_owned()));
    });

    return tokens;
}

fn visit_root_tokens(root: &SyntaxNode, mut visitor: impl FnMut(&str, &str)) {
    let mut names = HashMap::new();
    let green = root.green();
    let mut stack = vec![green.children()];

    while let Some(children) = stack.last_mut() {
        match children.next() {
            None => {
                stack.pop();
            }
            Some(NodeOrToken::Node(node)) => stack.push(node.children()),
            Some(NodeOrToken::Token(token)) => {
                let kind = SyntaxKind::from(token.kind().0);
                if kind != SyntaxKind::WHITESPACE {
                    let name: &String = names
                        .entry(kind)
                        .or_insert_with(|| return format!("{kind:?}"));

                    visitor(name.as_str(), token.text());
                }
            }
        }
    }
}

fn same_root_tokens(left: &SyntaxNode, right: &SyntaxNode) -> bool {
    let left_green = left.green();
    let right_green = right.green();

    let mut left_stack = vec![left_green.children()];

    let mut right_stack = vec![right_green.children()];

    loop {
        let left_next = loop {
            let Some(children) = left_stack.last_mut() else {
                break None;
            };
            match children.next() {
                None => {
                    left_stack.pop();
                }
                Some(NodeOrToken::Node(node)) => left_stack.push(node.children()),
                Some(NodeOrToken::Token(token)) => {
                    if SyntaxKind::from(token.kind().0) != SyntaxKind::WHITESPACE {
                        break Some((token.kind().0, token.text()));
                    }
                }
            }
        };

        let right_next = loop {
            let Some(children) = right_stack.last_mut() else {
                break None;
            };
            match children.next() {
                None => {
                    right_stack.pop();
                }
                Some(NodeOrToken::Node(node)) => right_stack.push(node.children()),
                Some(NodeOrToken::Token(token)) => {
                    if SyntaxKind::from(token.kind().0) != SyntaxKind::WHITESPACE {
                        break Some((token.kind().0, token.text()));
                    }
                }
            }
        };

        match (left_next, right_next) {
            (None, None) => return true,
            (Some(a), Some(b)) if a == b => {}
            _ => return false,
        }
    }
}
