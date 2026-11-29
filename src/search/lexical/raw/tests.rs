use super::*;
use crate::history::parser::normalize_whitespace;
use crate::search::lexical::{count_adjacent_pairs, count_prefix_matches, normalize_for_search};

/// The counts matching the normalised text finds, which the raw matcher must
/// reproduce: whitespace collapsed, then lowercased with separators as
/// spaces.
fn normalised_counts(
    text: &str,
    words: &[&str],
    pairs: &[String],
    literals: &[Literal],
) -> (Vec<bool>, Vec<usize>, usize, Vec<bool>, bool) {
    let collapsed = normalize_whitespace(text);
    let normalised = normalize_for_search(&collapsed);
    (
        words.iter().map(|word| normalised.contains(word)).collect(),
        words
            .iter()
            .map(|word| count_prefix_matches(&normalised, word, PREFIX_LIMIT))
            .collect(),
        count_adjacent_pairs(&normalised, pairs, ADJACENCY_LIMIT),
        literals
            .iter()
            .map(|literal| literal.matches(&collapsed))
            .collect(),
        !collapsed.is_empty(),
    )
}

fn raw_counts(
    text: &str,
    words: &[&str],
    pairs: &[String],
    literals: &[Literal],
) -> (Vec<bool>, Vec<usize>, usize, Vec<bool>, bool) {
    let query = RawQuery::new(words, pairs, literals);
    let mut matcher = query.matcher();
    let mut counts = matcher.counts();
    matcher.count(text, &mut counts);
    (
        counts.contains,
        counts.prefixes,
        counts.adjacency,
        counts.literals.iter().map(|texts| *texts > 0).collect(),
        counts.has_text,
    )
}

const TEXTS: &[&str] = &[
    "",
    "   ",
    "Hello World, hello world: HELLO\tWORLD",
    "hello_world-foo/bar and foo - bar, foo-bar, foo  bar, foo_ bar",
    "  leading and trailing words  ",
    "tabs\tand\nnewlines\nmixed\n\nlines",
    "\u{130}stanbul istanbul ISTANBUL \u{130}word",
    "KELVIN \u{212A}elvin k \u{212A} kk \u{212A}word",
    "ß STRASSE straße Straße",
    "ΣΑΣ σας final sigma ΟΔΟΣ οδος",
    "SIGTERM\u{FF0C}属于这个 SIGTERM 属于",
    "中文\u{3000}测试\u{3001}标点\u{3002}中文测试",
    "foo\u{a0}bar foo\u{2003}\u{a0} bar foo\u{a0}\n bar",
    "aaa aa aaaa abab ababab a a a a",
    "éword Éword word 1word _word",
    "first item ends with alpha\nbeta starts the second",
    "x\n\ny",
    "word word word word word word word word word word word word a a a a a",
    "word",
    "WORD",
    "hello world",
    "swordfish sWord wordy keyword w wo wor",
    "éword wordé 中word word中 ÉWORD—WORD",
    "hello\u{2014}world hello\u{a0}WORLD hello_World",
    "The theme: then THE thesis; other bathe tHe eee e ee eE Ee",
    "cache  \t\n refresh, cache_refresh cache-refresh cache / refresh cacherefresh Cache\u{2003}REFRESH",
    "naïve café Naïve CAFÉ cafés xcafé",
];

const QUERIES: &[&str] = &[
    "word",
    "hello world",
    "foo bar",
    "istanbul",
    "i",
    "k",
    "kelvin",
    "elvin",
    "strasse",
    "straße",
    "σας",
    "οδος",
    "a",
    "aa",
    "abab",
    "a a",
    "alpha beta",
    "中文",
    "测试 标点",
    "sigterm 属于",
    "leading and trailing",
    "mixed lines",
    "b",
    "x y",
    "the",
    "t",
    "e",
    "ee",
    "the theme",
    "cache refresh",
    "café",
    "naïve café",
];

const LITERALS: &[&str] = &[
    "Hello World",
    "hello world",
    "alpha beta",
    "a b",
    "İstanbul",
    "foo bar",
    "x y",
    "ab",
    "trailing words",
    " leading",
    "kk",
];

#[test]
fn raw_counts_equal_counts_over_normalised_text() {
    let literals: Vec<Literal> = LITERALS
        .iter()
        .map(|literal| Literal::new((*literal).to_owned()))
        .collect();
    for query in QUERIES {
        let normalised = normalize_for_search(query);
        let words: Vec<&str> = normalised.split_whitespace().collect();
        let pairs: Vec<String> = words
            .windows(2)
            .map(|pair| format!("{} {}", pair[0], pair[1]))
            .collect();
        for text in TEXTS {
            assert_eq!(
                raw_counts(text, &words, &pairs, &literals),
                normalised_counts(text, &words, &pairs, &literals),
                "the raw counts equal the normalised counts: {query:?} in {text:?}"
            );
        }
    }
}

#[test]
fn normalising_keeps_whether_each_character_is_alphanumeric_outside_dotted_capital_i() {
    let changed = (0..=u32::from(char::MAX))
        .filter_map(char::from_u32)
        .filter(|ch| {
            let normalised = if is_word_separator(*ch) {
                ' '
            } else {
                ch.to_lowercase().last().unwrap_or(*ch)
            };
            normalised.is_alphanumeric() != ch.is_alphanumeric()
        })
        .collect::<Vec<_>>();

    assert_eq!(
        changed,
        ['\u{130}'],
        "only the dotted capital I normalises to a character of another class"
    );
}

#[test]
fn counts_stop_at_their_limits_across_texts() {
    let words = ["word"];
    let pairs = ["word word".to_owned()];
    let query = RawQuery::new(&words, &pairs, &[]);
    let mut matcher = query.matcher();
    let mut counts = matcher.counts();
    let text = "word word word word";
    for _ in 0..4 {
        matcher.count(text, &mut counts);
    }
    assert_eq!(
        (counts.prefixes[0], counts.adjacency),
        (PREFIX_LIMIT, ADJACENCY_LIMIT),
        "the counts summed over texts stop at their limits"
    );
    assert!(
        matcher.is_complete(&counts),
        "the counts are complete at their limits"
    );
}

#[test]
fn literal_counts_texts_containing_it_up_to_limit_in_query_without_words() {
    let literals = [Literal::new("fix version".to_owned())];
    let texts_counted = |words: &[&str]| {
        let query = RawQuery::new(words, &[], &literals);
        let mut matcher = query.matcher();
        let mut counts = matcher.counts();
        let mut completed_at = None;
        for text in 1..=12 {
            matcher.count("Fix Version, fix version", &mut counts);
            if completed_at.is_none() && matcher.is_complete(&counts) {
                completed_at = Some(text);
            }
        }
        matcher.count("another field", &mut counts);
        (counts.literals[0], completed_at)
    };

    assert_eq!(
        texts_counted(&[]),
        (LITERAL_TEXT_LIMIT, Some(LITERAL_TEXT_LIMIT)),
        "without words, the literal counts one for each text up to the limit"
    );
    assert_eq!(
        texts_counted(&["version"]),
        (1, Some(PREFIX_LIMIT / 2)),
        "with a word, the literal filters: it counts one text, and the counts are complete \
         once the word's two matches in each text reach the word's limit"
    );
}

/// True when a line of `text`, each ending at a line feed, contains every
/// term of `query`: every line counted alone.
fn some_line_counted_alone_contains_every_term(text: &str, query: &RawQuery<'_>) -> bool {
    text.split('\n').any(|line| {
        let mut matcher = query.matcher();
        let mut counts = matcher.counts();
        matcher.count(line, &mut counts);
        counts.contains_every_term()
    })
}

#[test]
fn line_check_finds_line_with_every_term_as_counting_every_line_does() {
    let phrase = [Literal::new("fix version".to_owned())];
    let queries: [(&[&str], &[Literal]); 7] = [
        (&["fix", "version"], &[]),
        (&["version", "fix", "the"], &[]),
        (&["version"], &phrase),
        (&[], &phrase),
        (&["kelvin", "word"], &[]),
        (&["istanbul", "word"], &[]),
        (&["σας", "fix"], &[]),
    ];
    let texts = [
        "",
        "fix\nversion",
        "fix the version",
        "a fix\nthe Fix Version here\nversion",
        "fix version\n",
        "\nfix\n\nversion fix",
        "version\nfix version fix version\nfix",
        "the fix\nthe version\nthe fix, the version",
        "prefix versions\nfixed version",
        "fix\tversion\nFix  Version",
        "\u{212A}elvin word\nistanbul",
        "word\n\u{212A}elvin\nKELVIN WORD",
        "\u{130}stanbul word",
        "ΣΑΣ fix\nσας\nfix σας",
    ];
    for (words, literals) in queries {
        let query = RawQuery::new(words, &[], literals);
        for text in texts {
            let mut matcher = query.matcher();
            let mut scratch = matcher.counts();
            assert_eq!(
                matcher.has_line_with_every_term(
                    SearchedText::new(text),
                    |byte| line_around(text, byte),
                    &mut scratch
                ),
                some_line_counted_alone_contains_every_term(text, &query),
                "words {words:?} and {} literals in {text:?}",
                literals.len()
            );
        }
    }
}
