//! Fuzzy matching utilities.
//!
//! Port of `packages/tui/src/fuzzy.ts` @ pi 0.82.1 (2efa728).
//!
//! Matches if all query characters appear in order (not necessarily
//! consecutive). Lower score = better match.

/// `FuzzyMatch` (fuzzy.ts:7-10).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FuzzyMatch {
    pub matches: bool,
    pub score: f64,
}

fn is_word_boundary_char(c: Option<char>) -> bool {
    matches!(c, None | Some(' ' | '\t' | '-' | '_' | '.' | '/' | ':'))
}

fn score_positions(text_lower: &[char], positions: &[usize]) -> f64 {
    let mut score = 0.0;
    let mut last_match_index = -1i64;
    let mut consecutive_matches = 0i64;
    for &index in positions {
        if last_match_index == index as i64 - 1 {
            consecutive_matches += 1;
            score -= (consecutive_matches * 5) as f64;
        } else {
            consecutive_matches = 0;
            if last_match_index >= 0 {
                score += ((index as i64 - last_match_index - 1) * 2) as f64;
            }
        }
        if is_word_boundary_char(index.checked_sub(1).map(|previous| text_lower[previous])) {
            score -= 10.0;
        }
        score += index as f64 * 0.1;
        last_match_index = index as i64;
    }
    score
}

/// `fuzzyMatch` (fuzzy.ts:12-96).
pub fn fuzzy_match(query: &str, text: &str) -> FuzzyMatch {
    let query_lower: Vec<char> = query.to_lowercase().chars().collect();
    let text_lower: Vec<char> = text.to_lowercase().chars().collect();

    let match_query = |normalized_query: &[char]| -> FuzzyMatch {
        if normalized_query.is_empty() {
            return FuzzyMatch {
                matches: true,
                score: 0.0,
            };
        }
        if normalized_query.len() > text_lower.len() {
            return FuzzyMatch {
                matches: false,
                score: 0.0,
            };
        }

        let mut positions = Vec::with_capacity(normalized_query.len());
        let mut last_match_index = -1i64;
        for character in normalized_query {
            let Some(index) = text_lower
                .iter()
                .enumerate()
                .skip((last_match_index + 1) as usize)
                .find(|(_, candidate)| *candidate == character)
                .map(|(index, _)| index)
            else {
                return FuzzyMatch {
                    matches: false,
                    score: 0.0,
                };
            };
            positions.push(index);
            last_match_index = index as i64;
        }

        let mut score = score_positions(&text_lower, &positions);
        for start in 0..=text_lower.len().saturating_sub(normalized_query.len()) {
            if text_lower[start..].starts_with(normalized_query) {
                for (offset, position) in positions.iter_mut().enumerate() {
                    *position = start + offset;
                }
                score = score.min(score_positions(&text_lower, &positions));
            }
        }

        if normalized_query == text_lower.as_slice() {
            score -= 100.0;
        }

        FuzzyMatch {
            matches: true,
            score,
        }
    };

    let primary_match = match_query(&query_lower);
    if primary_match.matches {
        return primary_match;
    }

    // Letters/digits transposition fallback (fuzzy.ts:65-86).
    let query_str: String = query_lower.iter().collect();
    let swapped_query = swap_letters_digits(&query_str);
    let Some(swapped) = swapped_query else {
        return primary_match;
    };
    let swapped_chars: Vec<char> = swapped.chars().collect();
    let swapped_match = match_query(&swapped_chars);
    if !swapped_match.matches {
        return primary_match;
    }
    FuzzyMatch {
        matches: true,
        score: swapped_match.score + 5.0,
    }
}

/// `abc123` → `123abc` and vice versa (fuzzy.ts:65-76).
fn swap_letters_digits(query: &str) -> Option<String> {
    let bytes = query.as_bytes();
    let is_alpha = |b: u8| b.is_ascii_lowercase();
    let is_digit = |b: u8| b.is_ascii_digit();

    // ^([a-z]+)([0-9]+)$
    if let Some(split) = bytes.iter().position(|&b| is_digit(b)) {
        let (letters, digits) = ((&query[..split]), (&query[split..]));
        if !letters.is_empty()
            && !digits.is_empty()
            && letters.bytes().all(is_alpha)
            && digits.bytes().all(is_digit)
        {
            return Some(format!("{digits}{letters}"));
        }
    }
    // ^([0-9]+)([a-z]+)$
    if let Some(split) = bytes.iter().position(|&b| is_alpha(b)) {
        let (digits, letters) = ((&query[..split]), (&query[split..]));
        if !digits.is_empty()
            && !letters.is_empty()
            && digits.bytes().all(is_digit)
            && letters.bytes().all(is_alpha)
        {
            return Some(format!("{letters}{digits}"));
        }
    }
    None
}

/// `fuzzyFilter` (fuzzy.ts:99-140): all whitespace/slash-separated tokens
/// must match; results are sorted best-first. Kept as a thin wrapper over
/// [`fuzzy_filter_with_penalty`] with no penalty (`fuzzy.ts` @ 23b38e60).
pub fn fuzzy_filter<T>(items: Vec<T>, query: &str, get_text: impl Fn(&T) -> String) -> Vec<T> {
    fuzzy_filter_with_penalty(items, query, get_text, |_| 0.0)
}

/// `fuzzyFilter` with an optional per-item score penalty (`getPenalty`,
/// fuzzy.ts:117-160 @ 23b38e60). The penalty is added to each matching
/// item's total score (lower is better), demoting it among similar matches
/// without hiding it. An empty query returns the input unchanged.
pub fn fuzzy_filter_with_penalty<T>(
    items: Vec<T>,
    query: &str,
    get_text: impl Fn(&T) -> String,
    get_penalty: impl Fn(&T) -> f64,
) -> Vec<T> {
    if query.trim().is_empty() {
        return items;
    }
    let tokens: Vec<&str> = query
        .trim()
        .split(|c: char| c.is_whitespace() || c == '/')
        .filter(|t| !t.is_empty())
        .collect();
    if tokens.is_empty() {
        return items;
    }

    let mut results: Vec<(T, f64)> = Vec::new();
    for item in items {
        let text = get_text(&item);
        let mut total_score = 0.0;
        let mut all_match = true;
        for token in &tokens {
            let m = fuzzy_match(token, &text);
            if m.matches {
                total_score += m.score;
            } else {
                all_match = false;
                break;
            }
        }
        if all_match {
            total_score += get_penalty(&item);
            results.push((item, total_score));
        }
    }
    results.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
    results.into_iter().map(|(item, _)| item).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_subsequence_matching() {
        assert!(fuzzy_match("snnt", "claude-sonnet-4-5").matches);
        assert!(!fuzzy_match("xyz", "claude-sonnet-4-5").matches);
        assert!(fuzzy_match("", "anything").matches);
    }

    #[test]
    fn test_exact_match_scores_best() {
        let exact = fuzzy_match("gpt-4o", "gpt-4o");
        let partial = fuzzy_match("gpt-4o", "gpt-4o-mini");
        assert!(exact.score < partial.score);
    }

    #[test]
    fn contiguous_occurrence_beats_a_greedy_scattered_match() {
        let text = "openrouter openrouter/anthropic/claude-opus";
        let matched = fuzzy_match("opus", text);
        assert!(matched.matches);
        assert_eq!(
            matched.score,
            score_positions(&text.chars().collect::<Vec<_>>(), &[39, 40, 41, 42])
        );
        assert!(matched.score < score_positions(&text.chars().collect::<Vec<_>>(), &[0, 1, 6, 42]));
        let long = format!("{}{}", "9".repeat(1020), "opus");
        assert!(fuzzy_match("opus", &long).matches);
        assert!(fuzzy_match("123e4567-e89b", "123e4567-e89b-42d3-a456-426614174000").matches);
    }

    #[test]
    fn test_fuzzy_filter_tokens_all_must_match() {
        let items = vec![
            "anthropic claude-sonnet",
            "anthropic claude-haiku",
            "openai gpt-4o",
        ];
        let filtered = fuzzy_filter(items, "anthropic sonnet", |s| s.to_string());
        assert_eq!(filtered, vec!["anthropic claude-sonnet"]);
    }

    #[test]
    fn penalty_reorders_close_matches_without_hiding_a_clearly_better_one() {
        let items = vec![
            ("qwen3.8-27b-draft", 40.0),
            ("qwen3.8-27b", 0.0),
            ("llama-3b", 20.0),
        ];
        let text = |item: &(&str, f64)| item.0.to_string();
        let penalty = |item: &(&str, f64)| item.1;

        // Equal scores keep the input order, so the draft comes first
        // without a penalty.
        let unpenalized: Vec<&str> = fuzzy_filter(items.clone(), "qwen", text)
            .into_iter()
            .map(|i| i.0)
            .collect();
        assert_eq!(unpenalized, vec!["qwen3.8-27b-draft", "qwen3.8-27b"]);
        let penalized: Vec<&str> = fuzzy_filter_with_penalty(items.clone(), "qwen", text, penalty)
            .into_iter()
            .map(|i| i.0)
            .collect();
        assert_eq!(penalized, vec!["qwen3.8-27b", "qwen3.8-27b-draft"]);
        // "3b" matches llama-3b as a word, qwen3.8-27b only through
        // scattered letters.
        assert_eq!(
            fuzzy_filter_with_penalty(items, "3b", text, penalty)[0].0,
            "llama-3b"
        );
    }

    #[test]
    fn penalty_does_not_drop_items_on_an_empty_query() {
        let items = vec![("b", 10.0), ("a", 20.0)];
        let result = fuzzy_filter_with_penalty(
            items,
            "",
            |item: &(&str, f64)| item.0.to_string(),
            |item| item.1,
        );
        assert_eq!(result, vec![("b", 10.0), ("a", 20.0)]);
    }
}
