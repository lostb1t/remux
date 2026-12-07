//! Title matching for search: how well a title answers a query, and a
//! typo-tolerant lookup over the library's stored movie and series titles
//! (the server-language title and every stored translation), backed by the
//! `media_search_titles_fts` trigram index.

use std::collections::{HashMap, HashSet};

use sqlx::SqlitePool;
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};
use uuid::Uuid;

use super::MediaKind;

/// Leading articles, in English and Spanish, that a query or title may carry
/// or leave out ("The Materialists" for "Materialists").
const ARTICLES: &[&str] = &[
    "the", "a", "an", "el", "la", "lo", "los", "las", "un", "una", "unos", "unas",
];

/// Words too common to look a title up by.
const STOP_WORDS: &[&str] = &["of", "and", "de", "del", "y", "en"];

/// The lowest trigram similarity that still counts as a typo of a title.
const FUZZY_THRESHOLD: f64 = 0.6;

/// Candidate titles read from the index per lookup, best first.
const CANDIDATES: i64 = 100;

/// Bounds the index query for very long input.
const MAX_PIECES: usize = 64;

/// How a title matches a query, best first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MatchTier {
    /// The same title, ignoring case, accents, punctuation and a leading article.
    Exact,
    /// The title starts with the query.
    Prefix,
    /// Every word of the query is a word of the title.
    AllTokens,
    /// Close enough to be a typo of the title.
    Fuzzy,
}

/// Lowercase, without accents, with every run of non-alphanumerics as one space.
pub fn normalize(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut pending_space = false;
    for c in s
        .nfd()
        .filter(|c| !is_combining_mark(*c))
    {
        if c.is_alphanumeric() {
            if pending_space && !out.is_empty() {
                out.push(' ');
            }
            pending_space = false;
            out.extend(c.to_lowercase());
        } else {
            pending_space = true;
        }
    }
    out
}

/// `query` without its leading English or Spanish article, if it has one and
/// something follows it.
pub fn strip_leading_article(query: &str) -> Option<&str> {
    let query = query.trim();
    let (first, rest) = query.split_once(char::is_whitespace)?;
    let rest = rest.trim_start();
    (!rest.is_empty() && ARTICLES.contains(&normalize(first).as_str())).then_some(rest)
}

/// Whether `query`, without its leading article, has fewer than 4 letters or
/// digits: too short for its prefix matches to mean much.
pub fn is_short_query(query: &str) -> bool {
    core(&normalize(query))
        .chars()
        .filter(|c| c.is_alphanumeric())
        .count()
        < 4
}

/// A normalized string without its leading article.
fn core(normalized: &str) -> &str {
    match normalized.split_once(' ') {
        Some((first, rest)) if ARTICLES.contains(&first) => rest,
        _ => normalized,
    }
}

fn trigrams(s: &str) -> HashSet<[char; 3]> {
    let padded: Vec<char> = "  "
        .chars()
        .chain(s.chars())
        .chain(std::iter::once(' '))
        .collect();
    padded
        .windows(3)
        .map(|w| [w[0], w[1], w[2]])
        .collect()
}

/// Dice coefficient of the two strings' trigram sets, 0.0 to 1.0.
fn similarity(a: &str, b: &str) -> f64 {
    let (a, b) = (trigrams(a), trigrams(b));
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    2.0 * a
        .intersection(&b)
        .count() as f64
        / (a.len() + b.len()) as f64
}

/// How `title` matches `query`, with a 0.0–1.0 similarity that orders titles
/// within a tier; `None` if it doesn't.
pub fn match_title(query: &str, title: &str) -> Option<(MatchTier, f64)> {
    let (q, t) = (normalize(query), normalize(title));
    if q.is_empty() || t.is_empty() {
        return None;
    }
    let (qc, tc) = (core(&q), core(&t));
    let score = similarity(qc, tc);
    if q == t || qc == tc {
        return Some((MatchTier::Exact, score));
    }
    if t.starts_with(&q) || tc.starts_with(qc) {
        return Some((MatchTier::Prefix, score));
    }
    let title_words: HashSet<&str> = t
        .split(' ')
        .collect();
    let query_words: Vec<&str> = qc
        .split(' ')
        .filter(|w| !STOP_WORDS.contains(w))
        .collect();
    if !query_words.is_empty()
        && query_words
            .iter()
            .all(|w| title_words.contains(w))
    {
        return Some((MatchTier::AllTokens, score));
    }
    // A typo of the whole title, or of its first words ("Godfater" for
    // "The Godfather Part II").
    let head: String = tc
        .split(' ')
        .take(
            qc.split(' ')
                .count(),
        )
        .collect::<Vec<_>>()
        .join(" ");
    let fuzzy = score.max(similarity(qc, &head));
    // Trigram similarity is harsh on a swapped or wrong letter in a short
    // title ("Mtarix" shares 3 of 7 trigrams with "Matrix"), so one such
    // typo counts too, once the query has 4 or more characters.
    let one_typo = || {
        qc.chars()
            .count()
            >= 4
            && (within_one_edit(qc, tc) || within_one_edit(qc, &head))
    };
    (fuzzy >= FUZZY_THRESHOLD || one_typo()).then_some((MatchTier::Fuzzy, fuzzy))
}

/// Whether `a` becomes `b` with at most one inserted, deleted, replaced or
/// swapped (adjacent) character.
fn within_one_edit(a: &str, b: &str) -> bool {
    let (a, b): (Vec<char>, Vec<char>) = (
        a.chars()
            .collect(),
        b.chars()
            .collect(),
    );
    let prefix = a
        .iter()
        .zip(&b)
        .take_while(|(x, y)| x == y)
        .count();
    let (a, b) = (&a[prefix..], &b[prefix..]);
    match (a.len(), b.len()) {
        (0, 0) | (0, 1) | (1, 0) => true,
        (la, lb) if la == lb => {
            a[1..] == b[1..]
                || (la >= 2 && a[0] == b[1] && a[1] == b[0] && a[2..] == b[2..])
        }
        (la, lb) if la == lb + 1 => a[1..] == *b,
        (la, lb) if la + 1 == lb => *a == b[1..],
        _ => false,
    }
}

/// The FTS5 query that finds titles sharing pieces with `query`: every
/// four-character run of each word (a word of three characters as is),
/// so a title still matches with a typo in it. A swap of two neighbouring
/// letters ("brekaing") touches every run of a short word, so each run is
/// also looked up with its middle letters swapped (and the first and last
/// run with their outer pair), which turns one run back into the title's.
/// `None` if no word is long enough to look up.
fn index_query(query: &str) -> Option<String> {
    fn swapped(run: &[char], at: usize) -> String {
        let mut run = run.to_vec();
        run.swap(at, at + 1);
        run.into_iter()
            .collect()
    }
    let normalized = normalize(query);
    let mut pieces: Vec<String> = vec![];
    for word in normalized
        .split(' ')
        .filter(|w| !ARTICLES.contains(w) && !STOP_WORDS.contains(w))
    {
        let chars: Vec<char> = word
            .chars()
            .collect();
        if chars.len() < 3 {
            continue;
        }
        if chars.len() == 3 {
            pieces.push(word.to_string());
            continue;
        }
        let last = chars.len() - 4;
        for (i, run) in chars
            .windows(4)
            .enumerate()
        {
            pieces.push(
                run.iter()
                    .collect(),
            );
            pieces.push(swapped(run, 1));
            if i == 0 {
                pieces.push(swapped(run, 0));
            }
            if i == last {
                pieces.push(swapped(run, 2));
            }
        }
    }
    pieces.sort();
    pieces.dedup();
    pieces.truncate(MAX_PIECES);
    (!pieces.is_empty()).then(|| {
        pieces
            .iter()
            .map(|p| format!("\"{p}\""))
            .collect::<Vec<_>>()
            .join(" OR ")
    })
}

/// A library title that matches a search.
#[derive(Debug, Clone, PartialEq)]
pub struct LibraryTitleMatch {
    pub media_id: Uuid,
    pub tier: MatchTier,
    pub score: f64,
}

/// The stored movies and series of `kinds` whose title, in any stored
/// language, matches `query`, best first: by tier, then similarity, then
/// popularity. At most `limit` of them.
pub async fn library_title_matches(
    db: &SqlitePool,
    query: &str,
    kinds: &[MediaKind],
    limit: usize,
) -> Result<Vec<LibraryTitleMatch>, sqlx::Error> {
    let kinds: Vec<String> = kinds
        .iter()
        .filter(|k| matches!(k, MediaKind::Movie | MediaKind::Series))
        .map(ToString::to_string)
        .collect();
    let Some(fts_query) = index_query(query) else {
        return Ok(vec![]);
    };
    if kinds.is_empty() || limit == 0 {
        return Ok(vec![]);
    }
    let mut qb = sqlx::QueryBuilder::new(
        "SELECT t.media_id, t.title, COALESCE(mm.popularity_all_time, 0.0) \
         FROM media_search_titles_fts f \
         JOIN media_search_titles t ON t.id = f.rowid \
         JOIN media m ON m.id = t.media_id \
         LEFT JOIN media_metrics mm ON mm.media_id = t.media_id \
         WHERE media_search_titles_fts MATCH ",
    );
    qb.push_bind(fts_query)
        .push(" AND m.kind IN (");
    let mut sep = qb.separated(", ");
    for kind in kinds {
        sep.push_bind(kind);
    }
    qb.push(") ORDER BY f.rank LIMIT ")
        .push_bind(CANDIDATES);
    let rows: Vec<(Uuid, String, f64)> = qb
        .build_query_as()
        .fetch_all(db)
        .await?;

    let mut best: HashMap<Uuid, (MatchTier, f64, f64)> = HashMap::new();
    for (media_id, title, popularity) in rows {
        let Some((tier, score)) = match_title(query, &title) else {
            continue;
        };
        best.entry(media_id)
            .and_modify(|b| {
                if (tier, -score) < (b.0, -b.1) {
                    *b = (tier, score, popularity);
                }
            })
            .or_insert((tier, score, popularity));
    }
    let mut matches: Vec<(LibraryTitleMatch, f64)> = best
        .into_iter()
        .map(|(media_id, (tier, score, popularity))| {
            (
                LibraryTitleMatch {
                    media_id,
                    tier,
                    score,
                },
                popularity,
            )
        })
        .collect();
    matches.sort_by(|(a, pa), (b, pb)| {
        a.tier
            .cmp(&b.tier)
            .then(
                b.score
                    .total_cmp(&a.score),
            )
            .then(pb.total_cmp(pa))
    });
    Ok(matches
        .into_iter()
        .take(limit)
        .map(|(m, _)| m)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_leading_english_and_spanish_articles() {
        assert_eq!(
            strip_leading_article("The Materialists"),
            Some("Materialists")
        );
        assert_eq!(strip_leading_article("  el  Padrino "), Some("Padrino"));
        assert_eq!(
            strip_leading_article("Las chicas del cable"),
            Some("chicas del cable")
        );
        assert_eq!(strip_leading_article("Materialists"), None);
        assert_eq!(strip_leading_article("The"), None, "nothing left to search");
        assert_eq!(strip_leading_article("Theory of Everything"), None);
    }

    #[test]
    fn normalize_folds_case_accents_and_punctuation() {
        assert_eq!(
            normalize("  Amélie: Le Fabuleux—Destin!"),
            "amelie le fabuleux destin"
        );
        assert_eq!(normalize("Señor de los Anillos"), "senor de los anillos");
    }

    #[test]
    fn tiers_rank_exact_then_prefix_then_tokens_then_typos() {
        let tier = |q, t| match_title(q, t).map(|(tier, _)| tier);
        assert_eq!(
            tier("the materialists", "Materialists"),
            Some(MatchTier::Exact)
        );
        assert_eq!(tier("El Padrino", "El padrino"), Some(MatchTier::Exact));
        assert_eq!(
            tier("Back to the", "Back to the Future"),
            Some(MatchTier::Prefix)
        );
        assert_eq!(
            tier("future back", "Back to the Future"),
            Some(MatchTier::AllTokens)
        );
        assert_eq!(tier("Godfater", "The Godfather"), Some(MatchTier::Fuzzy));
        assert_eq!(tier("Interstelar", "Interstellar"), Some(MatchTier::Fuzzy));
        assert_eq!(tier("Godfater", "Dewater"), None);
        assert_eq!(tier("brekaing bad", "Breaking Bad"), Some(MatchTier::Fuzzy));
        assert_eq!(tier("Mtarix", "The Matrix"), Some(MatchTier::Fuzzy));
        assert_eq!(tier("duen", "Dune"), Some(MatchTier::Fuzzy));
        assert_eq!(tier("alein", "Alien"), Some(MatchTier::Fuzzy));
        assert_eq!(tier("hre", "Her"), None, "too short for a one-letter typo");
        assert_eq!(tier("matrxi", "Mars"), None);
        assert!(MatchTier::Exact < MatchTier::Prefix);
        assert!(MatchTier::AllTokens < MatchTier::Fuzzy);
    }

    #[test]
    fn index_query_uses_four_character_pieces_without_articles() {
        let pieces = |q| {
            index_query(q)
                .unwrap()
                .split(" OR ")
                .map(|p| {
                    p.trim_matches('"')
                        .to_string()
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            pieces("The Godfater"),
            [
                "aetr", "ater", "atre", "daft", "dfat", "fate", "ftae", "gdof", "godf",
                "odfa", "ofda", "ogdf"
            ]
            .map(String::from)
        );
        assert!(
            pieces("brekaing").contains(&"eaki".to_string()),
            "a run of the swap undone is looked up"
        );
        assert_eq!(index_query("Her").as_deref(), Some("\"her\""));
        assert_eq!(index_query("Up"), None);
    }

    async fn test_db() -> SqlitePool {
        let db = crate::db::connect("sqlite::memory:", 10_000)
            .await
            .unwrap();
        crate::db::migrate(&db)
            .await
            .unwrap();
        db
    }

    async fn insert(db: &SqlitePool, title: &str, kind: &str) -> Uuid {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO media (id, title, kind, external_ids, locked_fields, created_at, updated_at) \
             VALUES (?, ?, ?, '{}', '[]', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
        )
        .bind(id)
        .bind(title)
        .bind(kind)
        .execute(db)
        .await
        .unwrap();
        id
    }

    async fn translate(db: &SqlitePool, id: Uuid, language: &str, title: &str) {
        sqlx::query(
            "INSERT INTO media_translations (media_id, language, kind, title) \
             VALUES (?, ?, 'movie', ?) \
             ON CONFLICT (media_id, language) DO UPDATE SET title = excluded.title",
        )
        .bind(id)
        .bind(language)
        .bind(title)
        .execute(db)
        .await
        .unwrap();
    }

    async fn ids(db: &SqlitePool, query: &str) -> Vec<(Uuid, MatchTier)> {
        library_title_matches(db, query, &[MediaKind::Movie, MediaKind::Series], 10)
            .await
            .unwrap()
            .into_iter()
            .map(|m| (m.media_id, m.tier))
            .collect()
    }

    /// A typo still finds the stored title; the best match comes first.
    #[tokio::test]
    async fn library_lookup_matches_typos() {
        let db = test_db().await;
        let godfather = insert(&db, "The Godfather", "movie").await;
        let interstellar = insert(&db, "Interstellar", "movie").await;
        insert(&db, "Dewater", "movie").await;
        insert(&db, "Interstice", "series").await;

        assert_eq!(ids(&db, "Godfater").await, [(godfather, MatchTier::Fuzzy)]);
        let found = ids(&db, "Interstelar").await;
        assert_eq!(found[0], (interstellar, MatchTier::Fuzzy), "{found:?}");
    }

    /// Two swapped letters change every four-character run of the word, so
    /// before the swapped runs were looked up only "bad" matched "brekaing
    /// bad", and the 100 index candidates filled up with shorter "bad" titles.
    #[tokio::test]
    async fn library_lookup_matches_swapped_letters() {
        let db = test_db().await;
        let breaking_bad = insert(&db, "Breaking Bad", "series").await;
        for n in 0..150 {
            insert(&db, &format!("Bad {n}"), "movie").await;
        }
        let found = ids(&db, "brekaing bad").await;
        assert_eq!(
            found.first(),
            Some(&(breaking_bad, MatchTier::Fuzzy)),
            "{found:?}"
        );
    }

    /// Translated titles are searched whatever the reader's language, and
    /// the index follows renames, translations and deletes.
    #[tokio::test]
    async fn library_lookup_follows_titles_and_translations() {
        let db = test_db().await;
        let godfather = insert(&db, "The Godfather", "movie").await;
        insert(&db, "Some Episode", "episode").await;
        translate(&db, godfather, "es", "El padrino").await;

        assert_eq!(
            ids(&db, "el padrino").await,
            [(godfather, MatchTier::Exact)]
        );
        assert!(
            ids(&db, "Some Episode")
                .await
                .is_empty(),
            "episodes aren't indexed"
        );

        translate(&db, godfather, "es", "El gran padrino").await;
        assert_eq!(ids(&db, "gran").await, [(godfather, MatchTier::Prefix)]);

        sqlx::query("UPDATE media SET title = 'The Godmother' WHERE id = ?")
            .bind(godfather)
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(ids(&db, "Godmother").await, [(godfather, MatchTier::Exact)]);

        sqlx::query("DELETE FROM media WHERE id = ?")
            .bind(godfather)
            .execute(&db)
            .await
            .unwrap();
        assert!(
            ids(&db, "Godmother")
                .await
                .is_empty()
        );
        assert!(
            ids(&db, "padrino")
                .await
                .is_empty()
        );
        sqlx::query(
            "INSERT INTO media_search_titles_fts (media_search_titles_fts) VALUES ('integrity-check')",
        )
        .execute(&db)
        .await
        .unwrap();
    }
}
