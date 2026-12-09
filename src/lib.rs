//! AssemblyScript parser plugin — full-parse mode.
//!
//! Handles `.as` files (AssemblyScript — TypeScript subset that compiles to Wasm).
//! Uses tree-sitter-typescript directly (no Python grammar package needed).
//!
//! NOTE: `.as` is also used by ActionScript; content-based detection at the Python
//! layer is recommended (AssemblyScript files import from `"assemblyscript"` and/or
//! use numeric type annotations like `i32`, `f64`, `v128`).
//!
//! AssemblyScript is a strict TypeScript subset so the TypeScript grammar parses it
//! correctly.  Class/interface/enum nodes map to class-like; function/method nodes
//! to method-like.

use intentumdiff_plugin_sdk::ts_convert::{convert_ts_direct, TsDirectHooks};
use intentumdiff_plugin_sdk::tree::{SemanticNode, SemanticNodeBuilder};

wit_bindgen::generate!({
    path: "wit/plugin.wit",
    world: "parser-plugin",
});

use crate::exports::intentdiff::plugin::parser::ExamplePair;
use crate::exports::intentdiff::plugin::parser::Guest;
use crate::exports::intentdiff::plugin::parser::LanguageInfoRecord;
use crate::exports::intentdiff::plugin::parser::ParserMode;

const PLUGIN_METADATA: &str = include_str!("../plugin_metadata.info");

fn language_info_for(ids: Vec<String>) -> Vec<LanguageInfoRecord> {
    let metadata = intentumdiff_plugin_sdk::metadata::parse_plugin_metadata(PLUGIN_METADATA);
    ids.into_iter()
        .map(|language_id| {
            let info = metadata.language_or_default(&language_id);
            LanguageInfoRecord {
                language_id: info.language_id,
                language_name: info.language_name,
                language_short_name: info.language_short_name,
                monaco_language: info.monaco_language,
                default_filename: info.default_filename,
                language_file_extensions: info.language_file_extensions,
                author: metadata.author().to_string(),
                plugin_version: metadata.plugin_version().to_string(),
                last_updated: metadata.last_updated().to_string(),
            }
        })
        .collect()
}
struct AssemblyScriptParser;

const TRIVIA: &[&str] = &["comment", "line_comment", "block_comment", "html_comment"];

fn is_class_like(node_type: &str) -> bool {
    matches!(
        node_type,
        "class_declaration"
            | "abstract_class_declaration"
            | "interface_declaration"
            | "enum_declaration"
            | "type_alias_declaration"
            | "ambient_declaration"
            | "ambient_module_declaration"
            | "module_declaration"
            | "namespace_declaration"
    )
}

fn is_method_like(node_type: &str) -> bool {
    matches!(
        node_type,
        "function_declaration"
            | "method_definition"
            | "generator_function_declaration"
            | "arrow_function"
            | "function_signature"
            | "method_signature"
            | "abstract_method_signature"
            | "constructor_declaration"
            | "lexical_declaration"
            | "variable_declaration"
    )
}

/// Named literal containers whose value IS their source text but whose payload sits in
/// child tokens. `string` must be the NAMED literal: the anonymous `string` keyword of a
/// predefined type annotation is a childless leaf labelled by its text already.
fn is_text_literal(node: tree_sitter::Node<'_>) -> bool {
    node.is_named() && matches!(node.kind(), "string" | "template_string" | "regex")
}

/// A template string's source with every `${...}` substitution replaced by its
/// canonical (comment- and layout-free) form.
fn canonical_template(node: tree_sitter::Node<'_>, source: &[u8]) -> String {
    let mut out = String::new();
    let mut at = node.start_byte();
    for i in 0..node.named_child_count() {
        let sub = node.named_child(i).unwrap();
        if sub.kind() != "template_substitution" {
            continue;
        }
        out.push_str(std::str::from_utf8(&source[at..sub.start_byte()]).unwrap_or(""));
        out.push_str("${");
        let mut tokens = Vec::new();
        for j in 0..sub.named_child_count() {
            canonical_tokens(sub.named_child(j).unwrap(), source, &mut tokens);
        }
        out.push_str(&join_tokens(&tokens));
        out.push('}');
        at = sub.end_byte();
    }
    out.push_str(std::str::from_utf8(&source[at..node.end_byte()]).unwrap_or(""));
    out
}

/// The non-trivia tokens of an expression; text literals stay atomic.
fn canonical_tokens(node: tree_sitter::Node<'_>, source: &[u8], out: &mut Vec<String>) {
    if TRIVIA.contains(&node.kind()) {
        return;
    }
    if node.kind() == "template_string" {
        out.push(canonical_template(node, source));
    } else if is_text_literal(node) || node.child_count() == 0 {
        let text = node.utf8_text(source).unwrap_or("");
        if !text.is_empty() {
            out.push(text.to_string());
        }
    } else {
        for i in 0..node.child_count() {
            canonical_tokens(node.child(i).unwrap(), source, out);
        }
    }
}

/// Concatenate tokens, separating only where two word characters would fuse.
fn join_tokens(tokens: &[String]) -> String {
    let word = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    let mut out = String::new();
    for t in tokens {
        if out.chars().last().is_some_and(word) && t.chars().next().is_some_and(word) {
            out.push(' ');
        }
        out.push_str(t);
    }
    out
}

fn label_for_ts(node: tree_sitter::Node<'_>, source: &[u8]) -> String {
    let txt = |n: tree_sitter::Node<'_>| n.utf8_text(source).unwrap_or("").to_string();
    // Text-literal containers label with their COMPLETE source text (#5): their payload
    // lives in unnamed/unkept children (`"`, string_fragment, escape_sequence,
    // regex_pattern), so the generic "(anonymous)" label made `"café"` -> `"cafe雪"`
    // hash identically and certify as style-only. No 120-char cap here: a cap would
    // mask any edit past the prefix of a long string.
    // Template strings keep their literal fragments verbatim, but each `${...}`
    // substitution is rendered from its trivia-free token stream (#7).
    if node.kind() == "template_string" {
        return canonical_template(node, source);
    }
    if is_text_literal(node) {
        return txt(node);
    }
    // Leaves label with their SOURCE TEXT (#46): with the generic "(anonymous)" label a
    // numeric-literal bump left both sides identical and hashed style-only.
    if node.child_count() == 0 {
        let text = txt(node);
        if !text.trim().is_empty() {
            return text.chars().take(120).collect();
        }
    }
    for i in 0..node.child_count() {
        let c = node.child(i).unwrap();
        match c.kind() {
            "identifier"
            | "type_identifier"
            | "property_identifier"
            | "private_property_identifier"
            | "shorthand_property_identifier" => return txt(c),
            "variable_declarator" => {
                for j in 0..c.child_count() {
                    let gc = c.child(j).unwrap();
                    if matches!(
                        gc.kind(),
                        "identifier" | "type_identifier" | "property_identifier"
                    ) {
                        return txt(gc);
                    }
                }
            }
            _ => {}
        }
    }
    "(anonymous)".to_string()
}

fn convert_ts(
    node: tree_sitter::Node<'_>,
    source: &[u8],
    id_prefix: &str,
    parent_class: Option<&str>,
) -> Option<SemanticNode> {
    convert_ts_direct(
        node,
        source,
        id_prefix,
        parent_class,
        &TsDirectHooks {
            is_trivia: &|kind| TRIVIA.contains(&kind),
            class_label: &|n, s| is_class_like(n.kind()).then(|| label_for_ts(n, s)),
            // Statements and literal leaves are semantic (#46): the old class/method-only
            // predicate dropped whole bodies from the tree, so a numeric-literal bump
            // hashed style-only (the corpus mutation finding).
            keep_childless: &|n| {
                is_class_like(n.kind())
                    || is_method_like(n.kind())
                    || matches!(
                        n.kind(),
                        // Operators are anonymous tree-sitter leaves, but changing
                        // their spelling changes semantics even when both operands and
                        // their enclosing AST scaffolds stay identical. Retain the whole
                        // expression/assignment operator family, not just * and **.
                        "+" | "-" | "*" | "/" | "%" | "**"
                            | "<<" | ">>" | ">>>"
                            | "&" | "|" | "^" | "~"
                            | "&&" | "||" | "??" | "!"
                            | "==" | "===" | "!=" | "!=="
                            | "<" | "<=" | ">" | ">="
                            | "=" | "+=" | "-=" | "*=" | "/=" | "%=" | "**="
                            | "<<=" | ">>=" | ">>>=" | "&=" | "|=" | "^="
                            | "&&=" | "||=" | "??=" | "++" | "--"
                            | "instanceof" | "in" | "as" | "satisfies"
                            | "number"
                            | "string"
                            | "template_string"
                            | "true"
                            | "false"
                            | "null"
                            | "regex"
                            | "expression_statement"
                            | "return_statement"
                            | "lexical_declaration"
                            | "variable_declaration"
                            | "if_statement"
                            | "for_statement"
                            | "while_statement"
                            | "do_statement"
                            | "throw_statement"
                            | "try_statement"
                            | "break_statement"
                            | "continue_statement"
                    )
            },
            unwrap_single: &|n, _| n.kind() == "export_statement",
            label: &|n, s| label_for_ts(n, s),
            is_method_like: &|n| is_method_like(n.kind()),
        },
    )
}

/// The tree for empty or whitespace-only input: the grammar's root with no children. The
/// SDK conformance suite requires a real tree here, not an error envelope.
fn empty_root(root: tree_sitter::Node<'_>) -> SemanticNode {
    let (start, end) = (root.start_position(), root.end_position());
    SemanticNodeBuilder::new(
        "0",
        root.kind(),
        root.kind(),
        start.row as u32,
        start.column as u32,
        end.row as u32,
        end.column as u32,
        "",
    )
    .build()
}

fn process_impl(source: &str) -> String {
    let mut parser = tree_sitter::Parser::new();
    let lang = tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into();
    if parser.set_language(&lang).is_err() {
        return r#"{"error":"Failed to load TypeScript grammar"}"#.to_string();
    }
    let tree = match parser.parse(source, None) {
        Some(t) => t,
        None => return r#"{"error":"Parse failed"}"#.to_string(),
    };
    let root = tree.root_node();
    match convert_ts(root, source.as_bytes(), "0", None) {
        Some(n) => serde_json::to_string(&n).unwrap_or_else(|e| format!(r#"{{"error":"{}"}}"#, e)),
        None if source.trim().is_empty() => serde_json::to_string(&empty_root(root))
            .unwrap_or_else(|e| serde_json::json!({ "error": e.to_string() }).to_string()),
        None => r#"{"error":"Empty semantic tree"}"#.to_string(),
    }
}

impl Guest for AssemblyScriptParser {
    fn get_parser_mode() -> ParserMode {
        ParserMode::FullParse
    }
    fn grammar_id() -> String {
        "assemblyscript".to_string()
    }
    fn detect_language(filename: String, content: String) -> String {
        if !filename.to_lowercase().ends_with(".as") {
            return String::new();
        }
        // AssemblyScript heuristics vs ActionScript (.as conflict):
        // AS files typically import from "assemblyscript" or use Wasm numeric types.
        if content.contains("\"assemblyscript\"")
            || content.contains(": i32")
            || content.contains(": i64")
            || content.contains(": f32")
            || content.contains(": f64")
            || content.contains(": v128")
            || content.contains("@external")
            || content.contains("@inline")
        {
            return "assemblyscript".to_string();
        }
        String::new()
    }
    fn preprocess_source(source: String) -> String {
        source
    }
    fn example(_language: String) -> ExamplePair {
        ExamplePair {
            old: "export function add(a: i32, b: i32): i32 {\n  return a + b;\n}\n\nexport function square(n: i32): i32 {\n  return n * n;\n}\n".to_string(),
            new: "export function add(a: i32, b: i32): i32 {\n  return a + b;\n}\n\nexport function square(n: i32): i32 {\n  return n ** 2;\n}\n\nexport function cube(n: i32): i32 {\n  return n ** 3;\n}\n".to_string(),
        }
    }
    fn process(input: String, _language: String, _filename: String) -> String {
        process_impl(&input)
    }
    fn trivia_node_types() -> Vec<String> {
        TRIVIA.iter().map(|s| s.to_string()).collect()
    }
    fn language_ids() -> Vec<String> {
        vec!["assemblyscript".to_string()]
    }
    fn language_info() -> Vec<LanguageInfoRecord> {
        language_info_for(Self::language_ids())
    }
    fn priority() -> i32 {
        0
    }
}

export!(AssemblyScriptParser);

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn compliance_process(source: &str) -> String {
        AssemblyScriptParser::process(source.to_string(), "assemblyscript".to_string(), String::new())
    }

    fn compliance_detect(filename: &str, content: &str) -> String {
        AssemblyScriptParser::detect_language(filename.to_string(), content.to_string())
    }

    intentumdiff_plugin_sdk::plugin_compliance_tests! {
        process: compliance_process,
        detect_fn: compliance_detect,
        detect_cases: [
            // `.as` is shared with ActionScript: detection also needs AssemblyScript markers.
            ("code.as", "import { memory } from \"assemblyscript\";\n", "assemblyscript"),
            ("module.as", "export function add(a: i32, b: i32): i32 { return a + b; }\n", "assemblyscript"),
            ("movie.as", "package { public class Main {} }\n", ""),
            ("notes.unrecognised-extension", "", ""),
        ],
        grammar_id: "assemblyscript",
        language_ids: ["assemblyscript"],
        samples: [
            &AssemblyScriptParser::example("assemblyscript".to_string()).old,
            &AssemblyScriptParser::example("assemblyscript".to_string()).new,
        ],
        exported_grammar_id: AssemblyScriptParser::grammar_id,
        exported_language_ids: AssemblyScriptParser::language_ids,
    }
    use crate::exports::intentdiff::plugin::parser::Guest;
    use intentumdiff_plugin_sdk::testing as t;

    #[test]
    fn grammar_id_nonempty() {
        assert!(!AssemblyScriptParser::grammar_id().is_empty());
    }

    #[test]
    fn language_ids_contain_grammar_id() {
        let gid = AssemblyScriptParser::grammar_id();
        let ids = AssemblyScriptParser::language_ids();
        assert!(
            ids.contains(&gid),
            "language_ids {:?} must contain {:?}",
            ids,
            gid
        );
    }

    #[test]
    fn detect_language_known_ext() {
        let r = AssemblyScriptParser::detect_language(
            "test.as".to_string(),
            "export function add(a: i32, b: i32): i32 { return a + b; }".to_string(),
        );
        assert_eq!(r.as_str(), "assemblyscript");
    }

    #[test]
    fn detect_language_unknown_ext() {
        let r = AssemblyScriptParser::detect_language(
            "test.xyz_notareal_ext_9z8y".to_string(),
            "".to_string(),
        );
        assert_eq!(r.as_str(), "");
    }

    #[test]
    fn process_impl_empty_returns_valid_json() {
        let out = process_impl("");
        t::assert_valid_json(&out, "process(empty)");
    }

    #[test]
    fn process_impl_whitespace_returns_valid_json() {
        let out = process_impl("   \n  ");
        t::assert_valid_json(&out, "process(whitespace)");
    }


    /// Operator identity must survive in every arithmetic family, not just
    /// the original multiplication/exponent test. These are real expressions.
    #[test]
    fn arithmetic_operator_replacements_preserve_semantic_identity() {
        fn find_token<'a>(
            node: &'a serde_json::Value, token: &str,
        ) -> Option<&'a serde_json::Value> {
            if node.get("label").and_then(serde_json::Value::as_str) == Some(token) {
                return Some(node);
            }
            node.get("children")
                .and_then(serde_json::Value::as_array)
                .and_then(|children| children.iter().find_map(|child| find_token(child, token)))
        }

        for (old_expr, new_expr, old_op, new_op) in [
            ("n + 1", "n - 1", "+", "-"),
            ("n / 2", "n % 2", "/", "%"),
            ("n << 1", "n >> 1", "<<", ">>"),
            ("n & 1", "n | 1", "&", "|"),
        ] {
            let old = format!("export function f(n: i32): i32 {{ return {old_expr}; }}");
            let new = format!("export function f(n: i32): i32 {{ return {new_expr}; }}");
            let old_tree: serde_json::Value =
                serde_json::from_str(&process_impl(&old)).expect("valid old parse");
            let new_tree: serde_json::Value =
                serde_json::from_str(&process_impl(&new)).expect("valid new parse");
            assert!(
                find_token(&old_tree, old_op).is_some(),
                "old operator {old_op:?} was lost for {old_expr:?}: {old_tree}"
            );
            assert!(
                find_token(&new_tree, new_op).is_some(),
                "new operator {new_op:?} was lost for {new_expr:?}: {new_tree}"
            );
            assert_ne!(
                old_tree.get("structural_hash"), new_tree.get("structural_hash"),
                "operator-only edit {old_expr:?} -> {new_expr:?} was masked"
            );
        }
    }

    /// Regression for Core #191: anonymous TypeScript operator terminals must survive
    /// semantic conversion; changing arithmetic operators is not formatting.
    #[test]
    fn binary_operator_tokens_are_preserved_in_source_tree() {
        fn has_token(node: &serde_json::Value, token: &str) -> bool {
            node.get("label").and_then(serde_json::Value::as_str) == Some(token)
                || node.get("children")
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|children| children.iter().any(|child| has_token(child, token)))
        }

        let old = "export function square(n: i32): i32 { return n * n; }\n";
        let new = "export function square(n: i32): i32 { return n ** 2; }\n";
        let old_tree: serde_json::Value =
            serde_json::from_str(&process_impl(old)).expect("old parser tree JSON");
        let new_tree: serde_json::Value =
            serde_json::from_str(&process_impl(new)).expect("new parser tree JSON");
        assert!(has_token(&old_tree, "*"), "old multiply operator is absent: {old_tree}");
        assert!(has_token(&new_tree, "**"), "new exponent operator is absent: {new_tree}");
        assert_ne!(
            old_tree.get("structural_hash"),
            new_tree.get("structural_hash"),
            "operator change must not retain the same structural hash"
        );
    }

    fn parse(src: &str) -> serde_json::Value {
        serde_json::from_str(&process_impl(src)).expect("valid parser tree JSON")
    }

    fn find_kind<'a>(node: &'a serde_json::Value, kind: &str) -> Vec<&'a serde_json::Value> {
        let mut out = Vec::new();
        if node.get("type").or_else(|| node.get("node_type")).and_then(serde_json::Value::as_str)
            == Some(kind)
        {
            out.push(node);
        }
        if let Some(children) = node.get("children").and_then(serde_json::Value::as_array) {
            for child in children {
                out.extend(find_kind(child, kind));
            }
        }
        out
    }

    fn label(node: &serde_json::Value) -> &str {
        node.get("label").and_then(serde_json::Value::as_str).unwrap_or("")
    }

    fn hash(node: &serde_json::Value) -> &str {
        node.get("structural_hash").and_then(serde_json::Value::as_str).unwrap_or("")
    }

    /// Regression for #5 (core case assemblyscript-unicode-payload): the returned string
    /// payload must survive in the literal's label and in every ancestor hash, with
    /// 0-based rows and UTF-8 byte columns.
    #[test]
    fn returned_unicode_string_payload_changes_semantic_hash() {
        let old = "export function message(): string { return \"café\"; }\n";
        let new = "export function message(): string { return \"cafe雪\"; }\n";
        let old_tree = parse(old);
        let new_tree = parse(new);

        let old_strings = find_kind(&old_tree, "string");
        let new_strings = find_kind(&new_tree, "string");
        let old_lit = old_strings.iter().find(|n| label(n) == "\"café\"")
            .unwrap_or_else(|| panic!("old payload missing: {old_tree}"));
        let new_lit = new_strings.iter().find(|n| label(n) == "\"cafe雪\"")
            .unwrap_or_else(|| panic!("new payload missing: {new_tree}"));
        assert_eq!(old_lit["position"]["start_line"], 0);
        assert_eq!(old_lit["position"]["start_col"], 43);
        assert_eq!(old_lit["position"]["end_col"], 50, "UTF-8 byte column for café");
        assert_eq!(new_lit["position"]["end_col"], 52, "UTF-8 byte column for cafe雪");
        assert_ne!(hash(old_lit), hash(new_lit));
        assert_ne!(hash(&old_tree), hash(&new_tree), "string payload edit masked at root");

        // The `string` return-type keyword is not a literal and keeps its keyword label.
        assert!(old_strings.iter().any(|n| label(n) == "string"));
    }

    /// The literal label is the COMPLETE payload: an edit past any display prefix of a
    /// long string must still change the hash.
    #[test]
    fn long_string_tail_edit_changes_semantic_hash() {
        let body = "x".repeat(300);
        let old = format!("export function m(): string {{ return \"{body}a\"; }}\n");
        let new = format!("export function m(): string {{ return \"{body}b\"; }}\n");
        assert_ne!(hash(&parse(&old)), hash(&parse(&new)));
    }

    /// Template-string and regex payloads are text literals too.
    #[test]
    fn template_and_regex_payload_edits_change_semantic_hash() {
        for (old, new) in [
            ("export function m(n: i32): string { return `a${n}b`; }\n",
             "export function m(n: i32): string { return `a${n}c`; }\n"),
            ("const r = /ab+/g;\n", "const r = /ab*/g;\n"),
        ] {
            assert_ne!(hash(&parse(old)), hash(&parse(new)), "{old:?} -> {new:?} masked");
        }
    }

    /// Controls: identity, layout and an ordinary comment keep the tree hash.
    #[test]
    fn string_identity_layout_and_comment_keep_hash() {
        let base = "export function message(): string { return \"café\"; }\n";
        let h = hash(&parse(base)).to_string();
        assert!(!h.is_empty());
        assert_eq!(h, hash(&parse(base)));
        assert_eq!(h, hash(&parse(&format!("\n{base}\n"))));
        assert_eq!(h, hash(&parse(&format!("// Ordinary comment\n{base}"))));
    }

    /// Regression for #7: whitespace and comments inside a `${...}` substitution are
    /// trivia; the literal fragments and the substitution's expression are not.
    #[test]
    fn template_substitution_trivia_keeps_label_and_hash() {
        let wrap = |t: &str| format!("export function m(n: i32, m: i32): string {{ return {t}; }}\n");
        let tmpl = |src: &str| {
            let tree = parse(src);
            let lits = find_kind(&tree, "template_string");
            assert!(!lits.is_empty(), "{tree}");
            (label(lits[0]).to_string(), hash(lits[0]).to_string(), hash(&tree).to_string())
        };
        let base = tmpl(&wrap("`a${n}b`"));
        assert_eq!(base.0, "`a${n}b`");
        for variant in ["`a${ /* comment */ n }b`", "`a${\n  n // note\n}b`", "`a${n }b`"] {
            assert_eq!(tmpl(&wrap(variant)), base, "{variant:?} is formatting-only");
        }
        for changed in ["`c${n}b`", "`a${m}b`", "`a${n + 1}b`", "`a${ n}b `"] {
            let other = tmpl(&wrap(changed));
            assert_ne!(other.1, base.1, "{changed:?} must change the literal hash");
            assert_ne!(other.2, base.2, "{changed:?} masked at root");
        }
        // Tokens that need separation keep it; nested templates are canonical too.
        assert_eq!(tmpl(&wrap("`${typeof  n}`")).0, "`${typeof n}`");
        assert_eq!(tmpl(&wrap("`x${ `y${ n }` }`")).0.as_str(), "`x${`y${n}`}`");
    }
}
