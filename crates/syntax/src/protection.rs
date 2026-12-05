use ra_ap_syntax::{SyntaxKind, SyntaxNode};
use std::collections::HashMap;

#[derive(Default)]
pub(crate) struct Protection {
    known: HashMap<SyntaxNode, bool>,
}

impl Protection {
    pub(crate) fn protected(&mut self, node: &SyntaxNode) -> bool {
        let mut pending = Vec::new();
        let mut inherited = false;
        for ancestor in node.ancestors() {
            if let Some(&known) = self.known.get(&ancestor) {
                inherited = known;
                break;
            }

            pending.push(ancestor);
        }

        for ancestor in pending.into_iter().rev() {
            inherited = inherited || attributes_protect(&ancestor);
            self.known.insert(ancestor, inherited);
        }
        return inherited;
    }
}

fn attributes_protect(ancestor: &SyntaxNode) -> bool {
    let mut has_derive = false;
    let mut has_derive_helper = false;
    for attr in ancestor
        .children()
        .filter(|child| return child.kind() == SyntaxKind::ATTR)
    {
        let mut tokens = attr
            .descendants_with_tokens()
            .filter_map(|element| return element.into_token())
            .filter(|token| return !token.kind().is_trivia());
        let Some(first) = tokens.next() else {
            return true;
        };

        if first.text() != "#" {
            return true;
        }

        let Some(second) = tokens.next() else {
            return true;
        };
        let (is_inner, open) = if second.text() == "!" {
            let Some(bracket) = tokens.next() else {
                return true;
            };
            (true, bracket)
        } else {
            (false, second)
        };

        if open.text() != "[" {
            return true;
        }

        let Some(name_token) = tokens.next() else {
            return true;
        };
        let after_name = tokens.next();
        let single_segment = after_name
            .as_ref()
            .is_some_and(|token| return matches!(token.text(), "(" | "=" | "]"));
        let has_paren = after_name
            .as_ref()
            .is_some_and(|token| return token.text() == "(");

        // Scan the attribute's non-trivia tokens for `rustfmt::skip` without
        // allocating a compacted string copy of the attribute. Inside a token
        // tree, `::` is tokenized as two `:` tokens rather than one `::`.
        let mut stage = u8::from(name_token.text() == "rustfmt");
        let advance = |stage: &mut u8, text: &str| match (*stage, text) {
            (3, "skip") => {
                *stage = 4;
            }
            (1, "::") | (2, ":") => {
                *stage = 3;
            }
            (1, ":") => {
                *stage = 2;
            }
            (_, "rustfmt") => {
                *stage = 1;
            }
            _ => {
                *stage = 0;
            }
        };

        if let Some(after) = &after_name {
            advance(&mut stage, after.text());
        }

        for token in tokens {
            advance(&mut stage, token.text());
            if stage == 4 {
                break;
            }
        }

        // A conditional skip is conservatively respected, rather than
        // attempting to duplicate rustfmt's cfg evaluation.
        if stage == 4 {
            return true;
        }

        if !single_segment {
            return true;
        }

        let name = name_token.text();

        if !is_inner && has_paren && name == "derive" && ancestor.kind() != SyntaxKind::SOURCE_FILE
        {
            has_derive = true;
        }

        // Unknown procedural attributes may rewrite original syntax. Do not
        // assume a valid original-source mapping through such a transform.
        let built_in = matches!(
            name,
            "allow"
                | "warn"
                | "deny"
                | "forbid"
                | "expect"
                | "cfg"
                | "cfg_attr"
                | "derive"
                | "doc"
                | "inline"
                | "cold"
                | "must_use"
                | "test"
                | "ignore"
                | "should_panic"
                | "track_caller"
                | "repr"
                | "deprecated"
                | "non_exhaustive"
                | "no_mangle"
                | "export_name"
                | "link_name"
                | "link"
                | "path"
                | "macro_export"
                | "macro_use"
                | "automatically_derived"
                | "unsafe"
                | "target_feature"
                | "no_std"
                | "no_main"
                | "recursion_limit"
                | "type_length_limit"
                | "feature"
        );

        if built_in {
            continue;
        }

        if matches!(
            name,
            "serde" | "clap" | "command" | "arg" | "value" | "schemars" | "strum"
        ) {
            has_derive_helper = true;
            continue;
        }
        return true;
    }

    return has_derive_helper && !has_derive;
}
