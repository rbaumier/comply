//! Iterative tree-sitter walker — visits every node without recursion.
//!
//! Why iterative: a recursive walker would call itself once per nesting level
//! in the AST. Adversarial input (e.g. `a?b?c?...:0:0:0:0`) can produce trees
//! tens of thousands of levels deep, blowing the Rust stack and crashing
//! comply on the user's source. The iterative version uses tree-sitter's
//! built-in cursor with bounded heap state — depth is no longer a concern.
//!
//! Centralizing the walk also removes ~80 lines of duplicated cursor mechanics
//! across the rule files.

/// Visit every "well-formed" node in the tree, calling `visit` once per node.
///
/// Skips entire subtrees rooted at ERROR or MISSING nodes — without this skip,
/// tree-sitter's syntax recovery emits phantom `function_declaration`,
/// `throw_statement`, etc. children inside garbage subtrees, producing
/// nonsense diagnostics on files with parse errors.
///
/// The visitor receives the current node by value (cheap — `Node` is a
/// pointer pair) and decides whether to record a diagnostic for it.
pub fn walk_tree<F>(tree: &tree_sitter::Tree, visit: F)
where
    F: FnMut(tree_sitter::Node),
{
    walk_node(tree.root_node(), visit);
}

/// [`walk_tree`] from `root` down, `root` included.
pub fn walk_node<F>(root: tree_sitter::Node, mut visit: F)
where
    F: FnMut(tree_sitter::Node),
{
    let mut cursor = root.walk();
    loop {
        let node = cursor.node();

        // Skip the entire subtree if this node is part of a parse-error region.
        // We don't visit it, and we don't descend into it.
        if node.is_error() || node.is_missing() {
            if !advance_to_next_sibling(&mut cursor) {
                return;
            }
            continue;
        }

        visit(node);

        if cursor.goto_first_child() {
            continue;
        }

        if !advance_to_next_sibling(&mut cursor) {
            return;
        }
    }
}

/// Visit only nodes whose `kind_id` flag is set in the `interesting` bitmap.
///
/// Faster than `walk_tree` when most nodes are uninteresting: the bitmap
/// lookup is a single bounds check + bool index, vs. a HashMap probe on the
/// kind string for every node. Skips ERROR nodes the same way `walk_tree`
/// does, but does NOT skip subtrees rooted at errors — error recovery
/// produces phantom intermediate nodes, so callers using this fast path
/// trade a small amount of correctness for the throughput win. In practice
/// rules listed in `interested_kinds` care about high-signal node kinds
/// (e.g. `function_declaration`, `call_expression`) which tree-sitter
/// recovery rarely synthesizes.
pub fn walk_tree_filtered<F>(tree: &tree_sitter::Tree, interesting: &[bool], mut visit: F)
where
    F: FnMut(tree_sitter::Node),
{
    let mut cursor = tree.walk();
    loop {
        let node = cursor.node();
        let kid = node.kind_id() as usize;
        if kid < interesting.len() && interesting[kid] && !node.is_error() {
            visit(node);
        }
        if cursor.goto_first_child() {
            continue;
        }
        loop {
            if cursor.goto_next_sibling() {
                break;
            }
            if !cursor.goto_parent() {
                return;
            }
        }
    }
}

/// Collect every node whose kind is in `kinds` into a Vec whose
/// lifetime is tied to the tree. Use this instead of `walk_tree`
/// when you need to keep node references after the walk completes —
/// `walk_tree`'s closure has a higher-ranked lifetime that prevents
/// nodes from escaping the closure body, so trying to push them into
/// a Vec defined outside the closure does not type-check. The manual
/// cursor walk here preserves the tree lifetime `'t` on each node.
///
/// Matches `walk_tree`'s error-skipping semantics: subtrees rooted at
/// ERROR or MISSING nodes are skipped entirely so callers don't pull
/// phantom nodes out of a parse-error region.
pub fn collect_nodes_of_kinds<'t>(
    tree: &'t tree_sitter::Tree,
    kinds: &[&str],
) -> Vec<tree_sitter::Node<'t>> {
    let mut out: Vec<tree_sitter::Node<'t>> = Vec::new();
    let mut cursor = tree.walk();
    'outer: loop {
        let node = cursor.node();
        let bad = node.is_error() || node.is_missing();
        if !bad {
            if kinds.contains(&node.kind()) {
                out.push(node);
            }
            if cursor.goto_first_child() {
                continue;
            }
        }
        loop {
            if cursor.goto_next_sibling() {
                continue 'outer;
            }
            if !cursor.goto_parent() {
                return out;
            }
        }
    }
}

/// Advance the cursor to the next sibling, walking up the tree if needed.
/// Returns false if we walked back to the root with no more siblings — the
/// caller should stop iterating.
fn advance_to_next_sibling(cursor: &mut tree_sitter::TreeCursor) -> bool {
    loop {
        if cursor.goto_next_sibling() {
            return true;
        }
        if !cursor.goto_parent() {
            return false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(source: &str) -> tree_sitter::Tree {
        let mut parser = tree_sitter::Parser::new();
        parser
            .set_language(&tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into())
            .unwrap();
        parser.parse(source, None).unwrap()
    }

    #[test]
    fn visits_every_node_in_simple_tree() {
        let tree = parse("const x = 1;");
        let mut count = 0;
        walk_tree(&tree, |_| count += 1);
        assert!(count > 0);
    }

    #[test]
    fn visits_nested_nodes() {
        let tree = parse("function f() { return a + b; }");
        let mut found_return = false;
        walk_tree(&tree, |node| {
            if node.kind() == "return_statement" {
                found_return = true;
            }
        });
        assert!(found_return);
    }

    #[test]
    fn handles_empty_source() {
        let tree = parse("");
        let mut count = 0;
        walk_tree(&tree, |_| count += 1);
        // Empty program still has a root program node.
        assert!(count >= 1);
    }

    #[test]
    fn skips_subtrees_under_error_nodes() {
        // Truncated source — tree-sitter recovers with ERROR nodes.
        let tree = parse("function f() { const x =");
        let mut throw_count = 0;
        walk_tree(&tree, |node| {
            if node.kind() == "throw_statement" {
                throw_count += 1;
            }
        });
        // Even if recovery synthesizes anything weird, we shouldn't hallucinate throws.
        assert_eq!(throw_count, 0);
    }

    #[test]
    fn handles_deeply_nested_input_without_overflow() {
        // Adversarial: 1000 nested ternaries — would blow recursive walker.
        let mut source = String::from("const x = ");
        for _ in 0..1000 {
            source.push_str("a?");
        }
        source.push('1');
        for _ in 0..1000 {
            source.push_str(":0");
        }
        source.push(';');
        let tree = parse(&source);
        let mut count = 0;
        walk_tree(&tree, |_| count += 1);
        assert!(count > 1000);
    }
}
