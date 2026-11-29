//! Local policy for one room. Callers verify signatures and handle withdrawals before applying it.

use std::collections::BTreeSet;
use std::fmt;

use serde::de::{Error as _, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

use crate::protocol::is_hex;

pub(crate) const SHORT_MS: i64 = 10_000;
pub(crate) const LONG_MS: i64 = 600_000;
pub(crate) const SHORT_LIMIT: usize = 5;
pub(crate) const LONG_LIMIT: usize = 30;
pub(crate) const MAX_AUTHORS: usize = 128;
pub(crate) const MAX_WORDS: usize = 32;
pub(crate) const MAX_WORD_BYTES: usize = 96;

/// UTC bucket numbers, based on the signed Unix timestamp in milliseconds, not arrival time.
pub(crate) fn buckets(signed_ms: i64) -> (i64, i64) {
    (
        signed_ms.div_euclid(SHORT_MS),
        signed_ms.div_euclid(LONG_MS),
    )
}

/// Counts are the distinct, previously accepted posts for the same room, key and buckets.
pub(crate) fn has_capacity(short_count: usize, long_count: usize) -> bool {
    short_count < SHORT_LIMIT && long_count < LONG_LIMIT
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct Rules {
    muted: BTreeSet<String>,
    blocked: BTreeSet<String>,
    words: BTreeSet<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RuleError {
    Action,
    Author,
    Word,
    AuthorLimit,
    WordLimit,
}

impl RuleError {
    pub(crate) fn text(&self, japanese: bool) -> &'static str {
        let (en, ja) = match self {
            Self::Action => ("Unknown moderation action.", "不明なモデレーション操作です"),
            Self::Author => (
                "Use a posting key of 64 lowercase hexadecimal digits.",
                "投稿鍵は64桁の小文字の16進数で指定してください",
            ),
            Self::Word => (
                "Enter a nonblank filter word of at most 96 UTF-8 bytes.",
                "フィルター語は空白だけにせず、UTF-8で96バイト以内にしてください",
            ),
            Self::AuthorLimit => (
                "This room already has 128 muted or blocked posting keys. Allow one first.",
                "この部屋では128件の投稿鍵をミュートまたはブロックしています。先に1件解除してください",
            ),
            Self::WordLimit => (
                "This room already has 32 filter words. Remove one first.",
                "この部屋にはすでに32件のフィルター語があります。先に1件削除してください",
            ),
        };
        if japanese { ja } else { en }
    }
}

impl fmt::Display for RuleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.text(false))
    }
}

impl std::error::Error for RuleError {}

pub(crate) fn posting_key(value: &str) -> Result<&str, RuleError> {
    is_hex(value, 64).then_some(value).ok_or(RuleError::Author)
}

pub(crate) fn filter_word(value: &str) -> Result<&str, RuleError> {
    let word = value.trim();
    if word.is_empty() || word.len() > MAX_WORD_BYTES {
        Err(RuleError::Word)
    } else {
        Ok(word)
    }
}

impl Rules {
    pub(crate) fn apply(&mut self, action: &str, value: &str) -> Result<bool, RuleError> {
        match action {
            "mute" | "block" | "allow" => {
                let value = posting_key(value)?;
                if action == "allow" {
                    return Ok(self.muted.remove(value) || self.blocked.remove(value));
                }
                let (to, from) = if action == "mute" {
                    (&mut self.muted, &mut self.blocked)
                } else {
                    (&mut self.blocked, &mut self.muted)
                };
                if to.contains(value) {
                    return Ok(false);
                }
                let key = match from.take(value) {
                    Some(key) => key,
                    None if to.len() + from.len() >= MAX_AUTHORS => {
                        return Err(RuleError::AuthorLimit);
                    }
                    None => value.to_owned(),
                };
                Ok(to.insert(key))
            }
            "add_word" | "remove_word" => {
                let word = filter_word(value)?;
                if action == "remove_word" {
                    return Ok(self.words.remove(word));
                }
                if self.words.contains(word) {
                    return Ok(false);
                }
                if self.words.len() >= MAX_WORDS {
                    return Err(RuleError::WordLimit);
                }
                Ok(self.words.insert(word.to_owned()))
            }
            _ => Err(RuleError::Action),
        }
    }

    pub(crate) fn blocked_authors(&self) -> &BTreeSet<String> {
        &self.blocked
    }

    pub(crate) fn is_blocked(&self, verified_key: &str) -> bool {
        self.blocked_authors().contains(verified_key)
    }

    pub(crate) fn hidden(&self, verified_key: &str, body: &str) -> bool {
        self.is_blocked(verified_key)
            || self.muted.contains(verified_key)
            || self.words.iter().any(|word| body.contains(word.as_str()))
    }
}

impl<'de> Deserialize<'de> for Rules {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Stored {
            #[serde(deserialize_with = "read_set::<_, true>")]
            muted: BTreeSet<String>,
            #[serde(deserialize_with = "read_set::<_, true>")]
            blocked: BTreeSet<String>,
            #[serde(deserialize_with = "read_set::<_, false>")]
            words: BTreeSet<String>,
        }

        let Stored {
            muted,
            blocked,
            words,
        } = Stored::deserialize(deserializer)?;
        if muted.len() + blocked.len() > MAX_AUTHORS {
            return Err(D::Error::custom(RuleError::AuthorLimit));
        }
        if !muted.is_disjoint(&blocked) {
            return Err(D::Error::custom(
                "a posting key cannot be both muted and blocked",
            ));
        }
        Ok(Self {
            muted,
            blocked,
            words,
        })
    }
}

// Check each persisted entry before retaining it; never collect a whole unchecked list first.
fn read_set<'de, D: Deserializer<'de>, const AUTHOR: bool>(
    d: D,
) -> Result<BTreeSet<String>, D::Error> {
    struct Set<const AUTHOR: bool>;
    impl<'de, const AUTHOR: bool> Visitor<'de> for Set<AUTHOR> {
        type Value = BTreeSet<String>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a bounded list of unique moderation rules")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut set = BTreeSet::new();
            while let Some(value) = seq.next_element::<String>()? {
                if AUTHOR {
                    if set.len() == MAX_AUTHORS {
                        return Err(A::Error::custom(RuleError::AuthorLimit));
                    }
                    posting_key(&value).map_err(A::Error::custom)?;
                } else {
                    if set.len() == MAX_WORDS {
                        return Err(A::Error::custom(RuleError::WordLimit));
                    }
                    if filter_word(&value) != Ok(value.as_str()) {
                        return Err(A::Error::custom(RuleError::Word));
                    }
                }
                if !set.insert(value) {
                    return Err(A::Error::custom("duplicate moderation rule"));
                }
            }
            Ok(set)
        }
    }
    d.deserialize_seq(Set::<AUTHOR>)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{from_value, json, to_value};

    fn key(n: usize) -> String {
        format!("{n:064x}")
    }

    #[test]
    fn author_modes_are_exclusive_reversible_and_idempotent() {
        let a = key(1);
        let b = key(2);
        let mut rules = Rules::default();
        for (action, changed, hidden, blocked) in [
            ("allow", false, false, false),
            ("mute", true, true, false),
            ("mute", false, true, false),
            ("block", true, true, true),
            ("block", false, true, true),
            ("mute", true, true, false),
            ("allow", true, false, false),
            ("block", true, true, true),
            ("allow", true, false, false),
        ] {
            assert_eq!(rules.apply(action, &a), Ok(changed));
            assert_eq!(rules.hidden(&a, ""), hidden);
            assert_eq!(rules.is_blocked(&a), blocked);
            assert!(!rules.hidden(&b, &a));
        }
        for invalid in [
            "a".repeat(63),
            "A".repeat(64),
            "g".repeat(64),
            format!(" {a}"),
        ] {
            for action in ["mute", "block", "allow"] {
                assert_eq!(rules.apply(action, &invalid), Err(RuleError::Author));
            }
        }
        assert_eq!(rules.apply("ban", &a), Err(RuleError::Action));
        assert_eq!(rules, Rules::default());
    }

    #[test]
    fn words_match_only_the_literal_case_sensitive_body() {
        let a = key(1);
        let mut rules = Rules::default();
        assert_eq!(rules.apply("add_word", "　A.*B\n"), Ok(true));
        assert_eq!(rules.apply("add_word", "A.*B"), Ok(false));
        assert!(rules.hidden(&a, "before A.*B after"));
        for body in ["", "a.*b", "A more B", "A.B"] {
            assert!(!rules.hidden(&a, body));
        }
        assert!(!rules.is_blocked(&a));
        assert_eq!(rules.apply("remove_word", " A.*B "), Ok(true));
        assert!(!rules.hidden(&a, "A.*B"));
        assert_eq!(rules.apply("remove_word", "A.*B"), Ok(false));
        rules.apply("add_word", &a).unwrap();
        assert!(!rules.hidden(&a, "different body"));
        let limit = "語".repeat(32);
        assert_eq!(rules.apply("add_word", &limit), Ok(true));
        for invalid in [" \t　".to_owned(), limit + "a"] {
            assert_eq!(rules.apply("add_word", &invalid), Err(RuleError::Word));
        }
    }

    #[test]
    fn full_lists_allow_reconfiguration_without_partial_mutations() {
        let mut rules = Rules::default();
        for i in 0..MAX_AUTHORS {
            rules
                .apply(if i % 2 == 0 { "mute" } else { "block" }, &key(i))
                .unwrap();
        }
        for i in 0..MAX_WORDS {
            rules.apply("add_word", &i.to_string()).unwrap();
        }
        let before = rules.clone();
        assert_eq!(
            rules.apply("mute", &key(MAX_AUTHORS)),
            Err(RuleError::AuthorLimit)
        );
        assert_eq!(rules.apply("add_word", "extra"), Err(RuleError::WordLimit));
        assert_eq!(rules.apply("add_word", "0"), Ok(false));
        assert_eq!(rules, before);
        assert_eq!(rules.apply("block", &key(0)), Ok(true));
        assert_eq!(rules.apply("allow", &key(1)), Ok(true));
        assert_eq!(rules.apply("mute", &key(MAX_AUTHORS)), Ok(true));
        assert_eq!(rules.apply("remove_word", "0"), Ok(true));
        assert_eq!(rules.apply("add_word", "extra"), Ok(true));
    }

    #[test]
    fn persisted_rules_are_canonical_and_cannot_bypass_limits() {
        let mut rules = Rules::default();
        rules.apply("mute", &key(2)).unwrap();
        rules.apply("mute", &key(1)).unwrap();
        rules.apply("block", &key(3)).unwrap();
        rules.apply("add_word", " needle ").unwrap();
        let stored = json!({"muted":[key(1),key(2)],"blocked":[key(3)],"words":["needle"]});
        assert_eq!(to_value(&rules).unwrap(), stored);
        assert_eq!(from_value::<Rules>(stored).unwrap(), rules);
        let authors: Vec<_> = (0..MAX_AUTHORS).map(key).collect();
        let words: Vec<_> = (0..=MAX_WORDS).map(|n| n.to_string()).collect();
        for bad in [
            json!({"muted":[key(0)],"blocked":[key(0)],"words":[]}),
            json!({"muted":["name"],"blocked":[],"words":[]}),
            json!({"muted":authors,"blocked":[key(MAX_AUTHORS)],"words":[]}),
            json!({"muted":[],"blocked":[],"words":words}),
            json!({"muted":[],"blocked":[],"words":["  word"]}),
            json!({"muted":[],"blocked":[],"words":["word", "word"]}),
        ] {
            assert!(from_value::<Rules>(bad).is_err());
        }
    }

    #[test]
    fn signed_timestamp_buckets_and_both_limits_are_exact() {
        assert_eq!(buckets(-1), (-1, -1));
        assert_eq!(buckets(0), (0, 0));
        assert_eq!(buckets(9_999), (0, 0));
        assert_eq!(buckets(10_000), (1, 0));
        assert_eq!(buckets(599_999), (59, 0));
        assert_eq!(buckets(600_000), (60, 1));
        assert!(has_capacity(4, 29));
        assert!(!has_capacity(5, 5));
        assert!(!has_capacity(0, 30));
        assert!(!has_capacity(usize::MAX, usize::MAX));
    }
}
