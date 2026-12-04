//! Brand icons for model names in the browser interface: Claude's spark before claude-opus-5-5, OpenAI's mark before
//! gpt-6.1, without a table of models kept here.
//!
//! The index and the icons ship in web/model-icons.json, which FreeHand's scripts/model-icons.py writes from two
//! public sources, so nothing is fetched at run time:
//! - the models.dev catalog: gateways list models as "<maker>/<model>" ("anthropic/claude-opus-4.5",
//!   "meta-llama/llama-4") and give each model a family, so the catalog says who made a model and what its family is
//!   called;
//! - the LobeHub icon set (@lobehub/icons-static-svg): a model's family ("claude", "gemini", "qwen") or its maker
//!   ("openai", "xai", "meta"), in colour where there is one. Only the icons some name leads to are kept.
//! A name neither knows gets no icon.
#![allow(dead_code)]

use regex_lite::Regex;
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::sync::LazyLock;

static BUNDLED: &str = include_str!("../web/model-icons.json");
static INDEX: LazyLock<Value> =
    LazyLock::new(|| serde_json::from_str(BUNDLED).unwrap_or_else(|_| Value::Object(Map::new())));
static SLUG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9-]{0,60}$").unwrap());
static DATED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"-(\d{8}|\d{4}-\d{2}-\d{2}|\d{4}|latest|preview|free|thinking|exp)$").unwrap());
static TRAILING_DIGITS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\d+$").unwrap());
static THREE_LETTERS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[a-z]{3}").unwrap());
static TWO_LETTERS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[a-z]{2}").unwrap());

/// "Claude-Opus-4.5" and "claude_opus_4_5" are one name: lower case, words joined by "-".
pub fn norm(name: &str) -> String {
    let lower = name.to_lowercase();
    lower
        .split(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit()))
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

/// A model's own name, without the date, a "latest" or the ":free" a service adds.
pub fn base(name: &str) -> String {
    let last = name.rsplit('/').next().unwrap_or("");
    let mut name = norm(last.split(':').next().unwrap_or("").trim_start_matches('~'));
    while DATED.is_match(&name) {
        name = DATED.replace(&name, "").into_owned();
    }
    name
}

fn without_trailing_digits(word: &str) -> String {
    TRAILING_DIGITS.replace(word, "").into_owned()
}

/// The icon of a family or maker word: "qwen3" is qwen, "x-ai" xai, "mistralai" mistral, "meta-llama" meta;
/// `loose`, for a maker, also an icon named after it ("xiaomi" is xiaomimimo).
fn brand(word: &str, icons: &HashSet<&str>, loose: bool) -> String {
    let word = norm(word);
    let mut tries = vec![
        word.clone(),
        without_trailing_digits(&word),
        word.replace('-', ""),
        word.split('-').next().unwrap_or("").to_string(),
    ];
    let shorter: Vec<String> = tries
        .iter()
        .filter(|t| t.ends_with("ai") && t.chars().count() > 4)
        .map(|t| t[..t.len() - 2].to_string())
        .collect();
    tries.extend(shorter);
    let mut seen = HashSet::new();
    for t in tries.iter().filter(|t| !t.is_empty() && seen.insert(t.as_str())) {
        let color = format!("{t}-color");
        if icons.contains(color.as_str()) {
            return color;
        }
        if icons.contains(t.as_str()) {
            return t.clone();
        }
    }
    if loose && word.chars().count() >= 4 {
        let prefix = word.replace('-', "");
        let mut sorted: Vec<&str> = icons.iter().copied().collect();
        sorted.sort();
        let starts: Vec<&str> = sorted.into_iter().filter(|i| i.starts_with(&prefix)).collect();
        return starts.iter().find(|i| i.ends_with("-color")).or(starts.first()).map_or(String::new(), |i| i.to_string());
    }
    String::new()
}

fn text<'a>(map: &'a Value, key: &str) -> Option<&'a str> {
    map.get(key).and_then(Value::as_str)
}

/// The icon's name for a model's name, or "" when neither source knows it.
///
/// "acme-dev-anthropic-claude-opus-5-5-20260101": the longest end of the name the catalog knows (or a family it
/// knows, for a model newer than the catalog) is the model, and what comes before it a gateway's words.
pub fn icon_for(model: &str, data: &Value) -> String {
    let icons: HashSet<&str> =
        data.get("icons").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
    if icons.is_empty() || model.is_empty() {
        return String::new();
    }
    let empty = Value::Object(Map::new());
    let models = data.get("models").filter(|v| v.is_object()).unwrap_or(&empty);
    let families = data.get("families").filter(|v| v.is_object()).unwrap_or(&empty);
    let family_of = data.get("family_of").filter(|v| v.is_object()).unwrap_or(&empty);
    let parts: Vec<&str> = model.split('/').collect();
    let hints: Vec<String> = parts[..parts.len() - 1].iter().map(|p| norm(p)).collect();
    let based = base(model);
    let words: Vec<&str> = based.split('-').collect();
    let (mut found_at, mut maker, mut family) = (None, String::new(), String::new());
    for i in 0..words.len() {
        let name = words[i..].join("-");
        if let Some(who) = text(models, &name) {
            found_at = Some(i);
            maker = who.to_string();
            family = text(family_of, &name).unwrap_or("").to_string();
            break;
        }
        let fam = (i + 1..=words.len().min(i + 3)).rev().map(|j| words[i..j].join("-")).find(|f| families.get(f).is_some());
        if let Some(fam) = fam {
            found_at = Some(i);
            maker = text(families, &fam).unwrap_or("").to_string();
            family = fam;
            break;
        }
    }
    let heads: HashSet<&str> =
        data.get("heads").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
    let named: Vec<&str> = words.iter().copied().filter(|w| heads.contains(without_trailing_digits(w).as_str())).collect();
    let Some(found_at) = found_at else {
        // neither knows it (or there is no catalog): a word of the name that is a brand, a family's first
        for w in named.iter().chain(words.iter()) {
            if THREE_LETTERS.is_match(w) {
                let got = brand(w, &icons, false);
                if !got.is_empty() {
                    return got;
                }
            }
        }
        return hints.iter().map(|h| brand(h, &icons, false)).find(|g| !g.is_empty()).unwrap_or_default();
    };
    // a family's own icon (Claude's spark, Gemini's) before its maker's (Anthropic's, Google's); a host that serves
    // a model under its own name (groq's llama-3.3-70b-versatile) is not its maker, the family's maker is
    let family_head = family.split('-').next().unwrap_or("").to_string();
    let family_maker = text(families, &family).unwrap_or("").to_string();
    let mut tries: Vec<(&str, bool)> = vec![(words[found_at], false)];
    tries.extend(named.iter().map(|w| (*w, false)));
    tries.push((&family_head, false));
    tries.push((&family_maker, true));
    tries.push((&maker, true));
    tries.extend(hints.iter().map(|h| (h.as_str(), true)));
    for (word, loose) in tries {
        if !word.is_empty() && TWO_LETTERS.is_match(word) {
            let got = brand(word, &icons, loose);
            if !got.is_empty() {
                return got;
            }
        }
    }
    String::new()
}

pub fn icons_for(names: &[String]) -> Map<String, Value> {
    names.iter().map(|n| (n.clone(), Value::String(icon_for(n, &INDEX)))).collect()
}

/// The icon's SVG, as bundled.
pub fn svg(slug: &str) -> Option<Vec<u8>> {
    if !SLUG.is_match(slug) {
        return None;
    }
    INDEX.get("svg")?.get(slug)?.as_str().map(|body| body.as_bytes().to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    // FreeHand's modelicons.build() of its tests' scripted catalog and icon set: with both, without the catalog,
    // without the icons (tests/differential/model_icons.py).
    const BUILT: &str = include_str!("../tests/fixtures/model-icons/index.jsonl");

    fn built() -> Vec<Value> {
        BUILT.lines().map(|line| serde_json::from_str(line).unwrap()).collect()
    }

    #[test]
    fn a_model_name_gets_the_icon_of_its_family_or_maker() {
        let index = &built()[0];
        for (name, icon) in [
            ("claude-opus-4-5", "claude-color"),
            ("claude-opus-9-1", "claude-color"),
            ("acme-dev-anthropic-claude-opus-4-5-20260101", "claude-color"),
            ("us.anthropic.claude-sonnet-4-5-20250929-v1:0", "claude-color"),
            ("gpt-5.2", "openai"),
            ("gpt-6.1-codex", "openai"),
            ("acme-gpt-6.1-sol", "openai"),
            ("o3-mini", "openai"),
            ("gpt-oss-120b", "openai"),
            ("llama-3.3-70b-versatile", "meta-color"),
            ("grok-4", "grok"),
            ("qwen3-coder-plus", "qwen-color"),
            ("mistral-large-latest", "mistral-color"),
            ("openrouter/anthropic/claude-opus-4.5", "claude-color"),
            ("totally-unknown-model", ""),
            ("", ""),
        ] {
            assert_eq!(icon_for(name, index), icon, "{name}");
        }
    }

    #[test]
    fn without_a_catalog_a_brand_named_in_the_model_name_is_used() {
        let all = built();
        assert_eq!(icon_for("claude-opus-4-5", &all[1]), "claude-color");
        assert_eq!(icon_for("mystery-7b", &all[1]), "");
        assert_eq!(icon_for("gpt-5", &all[2]), "");
    }

    #[test]
    fn the_bundled_index_names_what_freehand_names() {
        // icons_for() as FreeHand gives it for the same names and bundled index (tests/differential/model_icons.py)
        let names: Vec<String> = serde_json::from_str(include_str!("../tests/fixtures/model-icons/names.json")).unwrap();
        let expected: Value = serde_json::from_str(include_str!("../tests/fixtures/model-icons/expected.json")).unwrap();
        assert_eq!(Value::Object(icons_for(&names)), expected);
    }

    #[test]
    fn every_icon_the_index_can_name_is_bundled_and_draws_nothing_but_shapes() {
        let icons: HashSet<&str> = INDEX["icons"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        let svgs = INDEX["svg"].as_object().unwrap();
        assert!(!icons.is_empty());
        assert_eq!(icons, svgs.keys().map(String::as_str).collect::<HashSet<_>>());
        let unsafe_markup = Regex::new(r"(?i)<script|\son[a-z]+=|javascript:|<foreignObject").unwrap();
        for slug in icons {
            let body = svg(slug).unwrap();
            assert!(body.starts_with(b"<svg"), "{slug}");
            assert!(!unsafe_markup.is_match(std::str::from_utf8(&body).unwrap()), "{slug}");
        }
        assert_eq!(svg("not-an-icon"), None);
        assert_eq!(svg("../auth"), None);
        assert_eq!(svg("Claude-color"), None);
    }

    #[test]
    fn names_are_normalised_and_dates_dropped() {
        assert_eq!(norm("Claude-Opus-4.5"), "claude-opus-4-5");
        assert_eq!(norm("claude_opus_4_5"), "claude-opus-4-5");
        assert_eq!(base("openrouter/~anthropic/claude-sonnet-4-5-20250929-latest:free"), "claude-sonnet-4-5");
        assert_eq!(base("gemini-2.0-flash-exp-2025-01-01"), "gemini-2-0-flash");
    }
}
