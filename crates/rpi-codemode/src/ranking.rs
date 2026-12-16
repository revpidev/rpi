//! The ranker behind tool discovery: Okapi BM25 over a tool's name, its
//! description and parameters, and its namespace's text, with Unicode word
//! segmentation. Internal to pi-codemode; hosts search through
//! `searchCatalog()`.
//!
//! Port of `packages/codemode/src/ranking.ts` @ Pi v1.10.0 (23b38e60).

use std::collections::{HashMap, HashSet};

use serde_json::Value;

/// A tool as the ranker sees it: its name, its text, and the text of its
/// namespace (`SearchDocument`, ranking.ts:9-16).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchDocument {
    pub name: String,
    /// Description and parameter names and descriptions; not the name, which
    /// the ranker reads from `name`.
    pub text: String,
    /// Name, description, and instructions of the tool's namespace.
    pub namespace_text: Option<String>,
}

const K1: f64 = 1.2;
const B: f64 = 0.75;
/// A query term in the name counts this many times its IDF (ranking.ts:84).
const NAME_WEIGHT: f64 = 3.0;
/// A query term in the namespace text counts this many times its IDF
/// (ranking.ts:90).
const NAMESPACE_WEIGHT: f64 = 0.5;

/// Okapi BM25 (k1 1.2, b 0.75) over `text`, with the name and the namespace
/// as separate fields: the names of the best matches, best first; ties keep
/// document order (`rankDocuments`, ranking.ts:29-85).
pub fn rank_documents(query: &str, documents: &[SearchDocument], limit: usize) -> Vec<String> {
    let mut query_terms: Vec<String> = Vec::new();
    let mut query_set: HashSet<String> = HashSet::new();
    for term in tokenize(query) {
        if query_set.insert(term.clone()) {
            query_terms.push(term);
        }
    }
    if query_terms.is_empty() || documents.is_empty() || limit == 0 {
        return Vec::new();
    }
    let indexed: Vec<IndexedDocument> = documents.iter().map(index_document).collect();
    let total_length: usize = indexed.iter().map(|document| document.text_length).sum();
    let average_length = if total_length == 0 {
        1.0
    } else {
        total_length as f64 / indexed.len() as f64
    };
    let idf: HashMap<&String, f64> = query_terms
        .iter()
        .map(|term| {
            let frequency = indexed
                .iter()
                .filter(|document| {
                    document.name_terms.contains(term)
                        || document.text_counts.contains_key(term)
                        || document.namespace_terms.contains(term)
                })
                .count();
            (
                term,
                (1.0 + (indexed.len() as f64 - frequency as f64 + 0.5) / (frequency as f64 + 0.5))
                    .ln(),
            )
        })
        .collect();
    let full_name_bonus: f64 = query_terms
        .iter()
        .map(|term| idf.get(term).copied().unwrap_or(0.0))
        .sum();
    let exact_query = normalize_name(query);
    let mut matches: Vec<(usize, String, f64, usize, bool)> = Vec::new();
    for (index, document) in indexed.iter().enumerate() {
        let norm = K1 * (1.0 - B + (B * document.text_length as f64) / average_length);
        let mut score = 0.0;
        let mut covered = 0;
        for term in &query_terms {
            let count = document.text_counts.get(term).copied().unwrap_or(0) as f64;
            let weight = if document.name_terms.contains(term) {
                NAME_WEIGHT
            } else {
                0.0
            } + if document.namespace_terms.contains(term) {
                NAMESPACE_WEIGHT
            } else {
                0.0
            } + (count * (K1 + 1.0)) / (count + norm);
            if weight > 0.0 {
                covered += 1;
            }
            score += idf.get(term).copied().unwrap_or(0.0) * weight;
        }
        if score == 0.0 {
            continue;
        }
        if !document.local_name_terms.is_empty()
            && document
                .local_name_terms
                .iter()
                .all(|term| query_set.contains(term))
        {
            score += full_name_bonus;
        }
        matches.push((
            index,
            document.name.clone(),
            score,
            covered,
            is_exact_name_query(&exact_query, &document.name),
        ));
    }
    matches.sort_by(|left, right| {
        right
            .4
            .cmp(&left.4)
            .then(right.3.cmp(&left.3))
            .then(
                right
                    .2
                    .partial_cmp(&left.2)
                    .unwrap_or(std::cmp::Ordering::Equal),
            )
            .then(left.0.cmp(&right.0))
    });
    matches
        .into_iter()
        .take(limit)
        .map(|(_, name, _, _, _)| name)
        .collect()
}

struct IndexedDocument {
    name: String,
    name_terms: HashSet<String>,
    local_name_terms: Vec<String>,
    text_counts: HashMap<String, usize>,
    text_length: usize,
    namespace_terms: HashSet<String>,
}

fn index_document(document: &SearchDocument) -> IndexedDocument {
    let mut text_counts: HashMap<String, usize> = HashMap::new();
    for term in tokenize(&document.text) {
        *text_counts.entry(term).or_insert(0) += 1;
    }
    let text_length = text_counts.values().sum();
    let segments: Vec<&str> = document.name.split("__").collect();
    let local = segments.last().copied().unwrap_or(&document.name);
    let mut local_name_terms: Vec<String> = Vec::new();
    for term in tokenize(local) {
        if !local_name_terms.contains(&term) {
            local_name_terms.push(term);
        }
    }
    IndexedDocument {
        name: document.name.clone(),
        name_terms: tokenize(&document.name).into_iter().collect(),
        local_name_terms,
        text_counts,
        text_length,
        namespace_terms: tokenize(document.namespace_text.as_deref().unwrap_or(""))
            .into_iter()
            .collect(),
    }
}

/// `STOP_WORDS` (ranking.ts:120-142).
const STOP_WORDS: [&str; 21] = [
    "a", "an", "and", "are", "as", "at", "be", "by", "for", "from", "in", "is", "it", "of", "on",
    "or", "that", "the", "this", "to", "with",
];

/// Unicode word segmentation with identifier boundaries and English stop
/// words/singular forms (`tokenize`, ranking.ts:145-160).
pub fn tokenize(text: &str) -> Vec<String> {
    use unicode_normalization::UnicodeNormalization;
    use unicode_segmentation::UnicodeSegmentation;

    let nfc: Vec<char> = text.nfc().collect();
    let mut spaced: Vec<char> = Vec::with_capacity(nfc.len() + 8);
    for (index, character) in nfc.iter().enumerate() {
        if index > 0 {
            let previous = nfc[index - 1];
            let next = nfc.get(index + 1).copied();
            let split_lower_upper = (previous.is_ascii_lowercase() || previous.is_ascii_digit())
                && character.is_ascii_uppercase();
            let split_acronym = previous.is_ascii_uppercase()
                && character.is_ascii_uppercase()
                && next.is_some_and(|next| next.is_ascii_lowercase());
            if split_lower_upper || split_acronym {
                spaced.push(' ');
            }
        }
        spaced.push(*character);
    }
    let lowered: String = spaced.into_iter().flat_map(char::to_lowercase).collect();
    let mut normalized = String::with_capacity(lowered.len());
    let mut in_separator = false;
    for character in lowered.chars() {
        let word = character.is_alphabetic()
            || character.is_numeric()
            || unicode_normalization::char::is_combining_mark(character);
        if word {
            normalized.push(character);
            in_separator = false;
        } else if !in_separator {
            normalized.push(' ');
            in_separator = true;
        }
    }
    let words: Vec<String> = if normalized.chars().all(|character| {
        character.is_ascii_lowercase() || character.is_ascii_digit() || character == ' '
    }) {
        normalized.split(' ').map(str::to_owned).collect()
    } else {
        normalized
            .split_word_bounds()
            .filter(|word| {
                !word.is_empty()
                    && word.chars().all(|character| {
                        character.is_alphanumeric()
                            || unicode_normalization::char::is_combining_mark(character)
                    })
            })
            .map(str::to_owned)
            .collect()
    };
    words
        .into_iter()
        .filter(|word| !word.is_empty() && !STOP_WORDS.contains(&word.as_str()))
        .map(|word| {
            if word
                .chars()
                .all(|character| character.is_ascii_lowercase() || character.is_ascii_digit())
            {
                stem(&word)
            } else {
                word
            }
        })
        .collect()
}

/// Naive singular form, so `issues` matches `issue` and `searches` matches
/// `search` (`stem`, ranking.ts:163-168).
fn stem(term: &str) -> String {
    if term.len() > 4 && term.ends_with("ies") {
        return format!("{}y", &term[..term.len() - 3]);
    }
    if term.len() > 4
        && (term.ends_with("ches")
            || term.ends_with("shes")
            || term.ends_with("sses")
            || term.ends_with("xes")
            || term.ends_with("zes"))
    {
        return term[..term.len() - 2].to_owned();
    }
    if term.len() > 3 && term.ends_with('s') && !term.ends_with("ss") {
        return term[..term.len() - 1].to_owned();
    }
    term.to_owned()
}

/// Lowercase with characters invalid in script identifiers as `_`, so
/// `dev-radius` matches `dev_radius` (`normalizeName`, ranking.ts:171-176).
fn normalize_name(name: &str) -> String {
    name.trim()
        .to_lowercase()
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' || character == '$' {
                character
            } else {
                '_'
            }
        })
        .collect()
}

/// Whether the whole query is the tool's name: its full name or a suffix
/// after a `__` separator (`isExactNameQuery`, ranking.ts:183-186).
fn is_exact_name_query(query: &str, name: &str) -> bool {
    let normalized = normalize_name(name);
    normalized == query || normalized.ends_with(&format!("__{query}"))
}

/// Search text of a tool: its description and its parameters' names and
/// descriptions, following local `$ref`s (`toolSearchText`, ranking.ts:191-196).
pub fn tool_search_text(description: Option<&str>, input_schema: Option<&Value>) -> String {
    let mut parts: Vec<String> = vec![description.unwrap_or("").to_owned()];
    if let Some(schema) = input_schema {
        let mut seen: HashSet<usize> = HashSet::from([std::ptr::from_ref(schema) as usize]);
        schema_text(schema, schema, &mut seen, &mut parts);
    }
    parts
        .into_iter()
        .filter(|part| !part.trim().is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn decode_pointer_segment(segment: &str) -> Option<String> {
    let bytes = segment.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = std::str::from_utf8(bytes.get(index + 1..index + 3)?).ok()?;
            decoded.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    let decoded = String::from_utf8(decoded).ok()?;
    let mut output = String::with_capacity(decoded.len());
    let mut characters = decoded.chars();
    while let Some(character) = characters.next() {
        if character == '~' {
            match characters.next() {
                Some('0') => output.push('~'),
                Some('1') => output.push('/'),
                _ => return None,
            }
        } else {
            output.push(character);
        }
    }
    Some(output)
}

fn resolve_local_ref<'a>(reference: &str, root: &'a Value) -> Option<&'a Value> {
    if reference == "#" {
        return Some(root);
    }
    if !reference.starts_with("#/") {
        return None;
    }
    let mut target = root;
    for segment in reference[2..].split('/') {
        let key = decode_pointer_segment(segment)?;
        target = match target {
            Value::Object(object) => object.get(&key)?,
            Value::Array(array) => array.get(key.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(target)
}

/// Schema descriptions and property names, recursively, following local
/// `$ref`s into `root` (`schemaText`, ranking.ts:206-227).
fn schema_text(schema: &Value, root: &Value, seen: &mut HashSet<usize>, parts: &mut Vec<String>) {
    let Some(object) = schema.as_object() else {
        return;
    };
    if let Some(reference) = object.get("$ref").and_then(Value::as_str)
        && let Some(target) = resolve_local_ref(reference, root)
        && target.is_object()
    {
        let address = std::ptr::from_ref(target) as usize;
        if seen.insert(address) {
            schema_text(target, root, seen, parts);
        }
    }
    if let Some(description) = object.get("description").and_then(Value::as_str) {
        parts.push(description.to_owned());
    }
    if let Some(properties) = object.get("properties").and_then(Value::as_object) {
        for (name, property) in properties {
            parts.push(name.clone());
            schema_text(property, root, seen, parts);
        }
    }
    if let Some(items) = object.get("items") {
        schema_text(items, root, seen, parts);
    }
    for key in ["anyOf", "oneOf", "allOf"] {
        if let Some(variants) = object.get(key).and_then(Value::as_array) {
            for variant in variants {
                schema_text(variant, root, seen, parts);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    //! Ports `packages/codemode/test/ranking.test.ts` @ Pi v1.10.0.

    use super::*;
    use serde_json::json;

    fn doc(name: &str, text: &str) -> SearchDocument {
        SearchDocument {
            name: name.to_owned(),
            text: text.to_owned(),
            namespace_text: None,
        }
    }

    fn doc_ns(name: &str, text: &str, namespace_text: &str) -> SearchDocument {
        SearchDocument {
            name: name.to_owned(),
            text: text.to_owned(),
            namespace_text: Some(namespace_text.to_owned()),
        }
    }

    #[test]
    fn tokenize_splits_camel_case_and_snake_case_drops_stop_words_and_folds_plurals() {
        assert_eq!(
            tokenize("listIssues for the GitHub_repo"),
            ["list", "issue", "git", "hub", "repo"]
        );
        assert_eq!(
            tokenize("searches queries HTTPServer"),
            ["search", "query", "http", "server"]
        );
        assert_eq!(
            tokenize("repo.issues/search:queries"),
            ["repo", "issue", "search", "query"]
        );
    }

    #[test]
    fn tokenize_segments_unicode_words() {
        // UAX#29 word boundaries (`unicode-segmentation`): scripts with spaces
        // segment into words; Han/Kana and Thai have no dictionary dictionary
        // segmentation (Intl.Segmenter's ICU dictionaries are not replicated),
        // so their tokens are single UAX#29 segments. Queries still match
        // because both sides tokenize the same way.
        assert_eq!(
            tokenize("搜索仓库问题"),
            ["搜", "索", "仓", "库", "问", "题"]
        );
        assert_eq!(tokenize("文書を検索"), ["文", "書", "を", "検", "索"]);
        assert_eq!(tokenize("문서 검색"), ["문서", "검색"]);
        assert_eq!(
            tokenize("ค้นหาเอกสาร"),
            ["ค\u{e49}", "น", "ห", "า", "เ", "อ", "ก", "ส", "า", "ร"]
        );
        assert_eq!(tokenize("Поиск документов"), ["поиск", "документов"]);
        assert_eq!(tokenize("البحث عن الملفات"), ["البحث", "عن", "الملفات"]);
        assert_eq!(tokenize("फ़ाइल खोजें"), ["फ\u{93c}ाइल", "खोज\u{947}\u{902}"]);
        assert_eq!(tokenize("Éléments cafés"), ["éléments", "cafés"]);
    }

    #[test]
    fn tokenize_preserves_non_ascii_words_and_splits_mixed_identifiers() {
        assert_eq!(
            tokenize("搜索GitHub_repoIssues résumé cafés"),
            ["搜", "索", "git", "hub", "repo", "issue", "résumé", "cafés"]
        );
    }

    #[test]
    fn tokenize_normalizes_canonically_equivalent_text() {
        assert_eq!(tokenize("CAFÉ cafe\u{301}"), ["café", "café"]);
    }

    #[test]
    fn tokenize_ignores_whitespace_punctuation_and_emoji() {
        assert_eq!(tokenize(" \t，。!? 😀 "), Vec::<String>::new());
    }

    fn sample_documents() -> Vec<SearchDocument> {
        vec![
            doc(
                "mcp__github__list_issues",
                "List issues in a repository. state open or closed",
            ),
            doc("mcp__github__create_pull_request", "Open a pull request."),
            doc(
                "mcp__linear__search_issues",
                "Search Linear issues by text.",
            ),
            doc("mcp__docs__search", "Search the documentation."),
        ]
    }

    #[test]
    fn ranks_by_term_relevance_and_respects_the_limit() {
        let documents = sample_documents();
        assert_eq!(
            rank_documents("issue", &documents, 8),
            ["mcp__linear__search_issues", "mcp__github__list_issues"]
        );
        assert_eq!(
            rank_documents("pull requests", &documents, 8)[0],
            "mcp__github__create_pull_request"
        );
        assert_eq!(rank_documents("search", &documents, 1).len(), 1);
        assert_eq!(
            rank_documents("closed", &documents, 8),
            ["mcp__github__list_issues"]
        );
    }

    #[test]
    fn matches_unicode_queries() {
        for (text, query) in [
            ("搜索仓库问题", "问题"),
            ("文書を検索", "検索"),
            ("문서 검색", "검색"),
            ("ค้นหาเอกสาร", "เอกสาร"),
            ("Поиск документов", "документов"),
            ("البحث عن الملفات", "الملفات"),
            ("फ़ाइल खोजें", "खोजें"),
            ("Rechercher un café", "cafe\u{301}"),
        ] {
            let mut documents = sample_documents();
            documents.push(doc("localized", text));
            assert_eq!(
                rank_documents(query, &documents, 8),
                ["localized"],
                "{text}"
            );
        }
    }

    #[test]
    fn returns_nothing_for_unknown_or_empty_queries() {
        let documents = sample_documents();
        assert!(rank_documents("kubernetes", &documents, 8).is_empty());
        assert!(rank_documents("the", &documents, 8).is_empty());
        assert!(rank_documents("未知", &documents, 8).is_empty());
    }

    #[test]
    fn searches_the_namespace_text() {
        let namespaced = [doc_ns(
            "mcp__x__run",
            "Run it.",
            "mcp__x Kubernetes cluster tools",
        )];
        assert_eq!(
            rank_documents("kubernetes", &namespaced, 8),
            ["mcp__x__run"]
        );
    }

    #[test]
    fn ranks_a_tool_first_when_the_query_is_its_name() {
        let named = [
            doc(
                "mcp__app__queue_read",
                "Read a queued message of this thread.",
            ),
            doc(
                "mcp__dev-app__thread_read",
                "Read durable state and a paginated timeline from any thread. The default view returns user messages, assistant messages and plans. Continue with afterPosition until hasMore is false.",
            ),
        ];
        for query in [
            "thread_read",
            "dev_app__thread_read",
            "mcp__dev-app__thread_read",
            "Thread_Read",
        ] {
            assert_eq!(
                rank_documents(query, &named, 1),
                ["mcp__dev-app__thread_read"],
                "{query}"
            );
        }
        assert_eq!(rank_documents("read", &named, 1), ["mcp__app__queue_read"]);
    }

    #[test]
    fn ranks_a_name_match_above_mentions_in_descriptions() {
        let ci = [
            doc(
                "mcp__ci__status",
                "Deploy status: last deploy, deploy log, deploy errors.",
            ),
            doc(
                "mcp__ci__deploy_release",
                "Start a release of the current branch to an environment, run the migrations, switch traffic over, and wait until the new version is live and healthy.",
            ),
        ];
        assert_eq!(
            rank_documents("deploy", &ci, 1),
            ["mcp__ci__deploy_release"]
        );
    }

    #[test]
    fn ranks_a_tool_first_when_the_query_contains_its_whole_name() {
        let peekaboo = "mcp__peekaboo Peekaboo controls macOS apps by app name.";
        let named = [
            doc_ns(
                "mcp__peekaboo__see",
                "Capture the app window of the peekaboo app and describe the app.",
                peekaboo,
            ),
            doc_ns(
                "mcp__peekaboo__menu",
                "Click a menu item of an app.",
                peekaboo,
            ),
            doc_ns(
                "mcp__peekaboo__app",
                "Launch, quit, relaunch, focus, hide, or switch applications. Targets an application by name, bundle identifier, or process ID, and can wait until it is ready.",
                peekaboo,
            ),
            doc(
                "mcp__app__queue_read",
                "Read a queued message of this thread.",
            ),
            doc(
                "mcp__dev-app__thread_read",
                "Read durable state and a paginated timeline from any thread. The default view returns user messages, assistant messages and plans.",
            ),
        ];
        assert_eq!(
            rank_documents("peekaboo app", &named, 1),
            ["mcp__peekaboo__app"]
        );
        assert_eq!(
            rank_documents("open the peekaboo app tool", &named, 1),
            ["mcp__peekaboo__app"]
        );
        assert_eq!(
            rank_documents("read thread_read state", &named, 1),
            ["mcp__dev-app__thread_read"]
        );
        assert_eq!(
            rank_documents("describe window", &named, 1),
            ["mcp__peekaboo__see"]
        );
    }

    #[test]
    fn ranks_a_tool_matching_more_query_terms_first_whatever_the_scores() {
        let peekaboo = [
            doc(
                "mcp__peekaboo__app",
                "Launch, quit, focus, or switch applications by name or bundle identifier.",
            ),
            doc(
                "mcp__peekaboo__see",
                "Capture the app window and describe the UI elements of the app.",
            ),
            doc(
                "mcp__peekaboo__window",
                "Move, resize, or close a window of an app.",
            ),
            doc(
                "mcp__peekaboo__image",
                "Take a screenshot of the screen, an app, or a window.",
            ),
        ];
        assert_eq!(
            rank_documents("screenshot window", &peekaboo, 1),
            ["mcp__peekaboo__image"]
        );
        assert_eq!(
            rank_documents("describe app", &peekaboo, 1),
            ["mcp__peekaboo__see"]
        );
        assert_eq!(
            rank_documents("window", &peekaboo, 1),
            ["mcp__peekaboo__window"]
        );
    }

    fn search_text(input_schema: &Value) -> String {
        tool_search_text(Some("Inspect records"), Some(input_schema))
    }

    #[test]
    fn reads_names_and_descriptions_behind_local_references() {
        let text = search_text(&json!({
            "type": "object",
            "properties": { "options": { "$ref": "#/$defs/options" } },
            "$defs": {
                "options": { "type": "object", "properties": { "mode": { "type": "string", "description": "reconciliation" } } },
            },
        }));
        assert_eq!(text, "Inspect records options mode reconciliation");
    }

    #[test]
    fn follows_escaped_pointer_segments() {
        let text = search_text(&json!({
            "type": "object",
            "properties": { "range": { "$ref": "#/$defs/date~1range" } },
            "$defs": { "date/range": { "description": "fiscal period" } },
        }));
        assert_eq!(text, "Inspect records range fiscal period");
    }

    #[test]
    fn reads_recursive_and_shared_definitions_once() {
        let text = search_text(&json!({
            "type": "object",
            "properties": { "root": { "$ref": "#/$defs/node" }, "other": { "$ref": "#/$defs/node" }, "self": { "$ref": "#" } },
            "$defs": {
                "node": {
                    "description": "tree node",
                    "properties": { "children": { "type": "array", "items": { "$ref": "#/$defs/node" } } },
                },
            },
        }));
        assert_eq!(text, "Inspect records root tree node children other self");
    }

    #[test]
    fn leaves_out_unreferenced_definitions_and_remote_or_missing_references() {
        let text = search_text(&json!({
            "type": "object",
            "properties": {
                "remote": { "$ref": "https://example.com/schema.json#/$defs/x" },
                "missing": { "$ref": "#/$defs/missing" },
                "malformed": { "$ref": "#/$defs/%E0%A4%A" },
            },
            "$defs": { "unused": { "description": "reconciliation" } },
        }));
        assert_eq!(text, "Inspect records remote missing malformed");
    }
}
