use regex::Regex;
use serde_json::Value;
use std::cmp::Ordering;
use std::sync::OnceLock;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ResolverError {
    #[error("{0}")]
    Invalid(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemVer3(pub u64, pub u64, pub u64);

fn semver(tag: &str) -> Option<SemVer3> {
    let clean = tag.strip_prefix('v').unwrap_or(tag);
    if !clean
        .split('.')
        .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    let mut parts = clean.split('.');
    let a = parts.next()?.parse().ok()?;
    let b = parts.next().unwrap_or("0").parse().ok()?;
    let c = parts.next().unwrap_or("0").parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(SemVer3(a, b, c))
}

fn partial(text: &str) -> Result<Vec<u64>, ResolverError> {
    let text = text.trim();
    let text = text.strip_prefix('v').unwrap_or(text);
    let raw_parts: Vec<_> = text.split('.').collect();
    if raw_parts.is_empty()
        || raw_parts.len() > 3
        || raw_parts.iter().any(|part| {
            !matches!(*part, "x" | "X" | "*")
                && (part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()))
        })
    {
        return Err(ResolverError::Invalid(format!("invalid version {text:?}")));
    }
    let mut parts = Vec::new();
    for part in raw_parts {
        if matches!(part, "x" | "X" | "*") {
            break;
        }
        parts.push(
            part.parse::<u64>()
                .map_err(|_| ResolverError::Invalid(format!("invalid version {text:?}")))?,
        );
    }
    Ok(parts)
}

#[derive(Debug, Clone)]
pub enum Constraint {
    Gte(SemVer3),
    Gt(SemVer3),
    Lte(SemVer3),
    Lt(SemVer3),
    Eq(SemVer3),
}

fn low(parts: &[u64]) -> SemVer3 {
    SemVer3(
        parts.first().copied().unwrap_or(0),
        parts.get(1).copied().unwrap_or(0),
        parts.get(2).copied().unwrap_or(0),
    )
}

fn bump(parts: &[u64]) -> Result<SemVer3, ResolverError> {
    let mut next = parts.to_vec();
    let last = next
        .last_mut()
        .ok_or_else(|| ResolverError::Invalid("cannot bump an empty version".into()))?;
    *last = last
        .checked_add(1)
        .ok_or_else(|| ResolverError::Invalid("version component overflow".into()))?;
    Ok(low(&next))
}

pub fn parse_range(spec: &str) -> Result<Vec<Vec<Constraint>>, ResolverError> {
    let mut alternatives = Vec::new();
    for alternative in spec.split("||") {
        let alternative = alternative.trim().replace('\u{2013}', "-");
        if matches!(alternative.as_str(), "" | "*" | "x" | "X") {
            alternatives.push(Vec::new());
            continue;
        }
        static HYPHEN: OnceLock<Regex> = OnceLock::new();
        let hyphen = HYPHEN.get_or_init(|| Regex::new(r"^(\S+)\s+-\s+(\S+)$").unwrap());
        if let Some(captures) = hyphen.captures(&alternative) {
            let left = &captures[1];
            let right = &captures[2];
            let a = partial(left)?;
            let b = partial(right)?;
            let mut set = vec![Constraint::Gte(low(&a))];
            if b.len() == 3 {
                set.push(Constraint::Lte(low(&b)));
            } else {
                set.push(Constraint::Lt(bump(&b)?));
            }
            alternatives.push(set);
            continue;
        }
        let mut set = Vec::new();
        static TOKEN: OnceLock<Regex> = OnceLock::new();
        let tokens =
            TOKEN.get_or_init(|| Regex::new(r"(?:>=|<=|>|<|=|\^|~)?\s*[^\s<>=^~]+").unwrap());
        for token in tokens.find_iter(&alternative).map(|m| m.as_str().trim()) {
            let (op, text) = if let Some(rest) = token.strip_prefix(">=") {
                (">=", rest)
            } else if let Some(rest) = token.strip_prefix("<=") {
                ("<=", rest)
            } else if let Some(rest) = token.strip_prefix('>') {
                (">", rest)
            } else if let Some(rest) = token.strip_prefix('<') {
                ("<", rest)
            } else if let Some(rest) = token.strip_prefix('^') {
                ("^", rest)
            } else if let Some(rest) = token.strip_prefix('~') {
                ("~", rest)
            } else if let Some(rest) = token.strip_prefix('=') {
                ("=", rest)
            } else {
                ("", token)
            };
            let parts = partial(text.trim())?;
            match op {
                "^" => {
                    let p = low(&parts);
                    let up = if p.0 > 0 || parts.len() == 1 {
                        bump(&[p.0])?
                    } else if p.1 > 0 || parts.len() == 2 {
                        bump(&[0, p.1])?
                    } else {
                        bump(&[0, 0, p.2])?
                    };
                    set.push(Constraint::Gte(low(&parts)));
                    set.push(Constraint::Lt(up));
                }
                "~" => {
                    set.push(Constraint::Gte(low(&parts)));
                    if !parts.is_empty() {
                        set.push(Constraint::Lt(bump(&parts[..parts.len().min(2)])?));
                    }
                }
                "" | "=" => {
                    if parts.len() == 3 {
                        set.push(Constraint::Eq(low(&parts)));
                    } else {
                        set.push(Constraint::Gte(low(&parts)));
                        if !parts.is_empty() {
                            set.push(Constraint::Lt(bump(&parts)?));
                        }
                    }
                }
                ">" => {
                    if parts.len() < 3 {
                        if parts.is_empty() {
                            set.push(Constraint::Lt(SemVer3(0, 0, 0)));
                        } else {
                            set.push(Constraint::Gte(bump(&parts)?));
                        }
                    } else {
                        set.push(Constraint::Gt(low(&parts)));
                    }
                }
                "<" => set.push(Constraint::Lt(low(&parts))),
                ">=" => set.push(Constraint::Gte(low(&parts))),
                "<=" => {
                    if parts.len() < 3 {
                        if !parts.is_empty() {
                            set.push(Constraint::Lt(bump(&parts)?));
                        }
                    } else {
                        set.push(Constraint::Lte(low(&parts)));
                    }
                }
                _ => unreachable!(),
            }
        }
        alternatives.push(set);
    }
    Ok(alternatives)
}

fn cmp3(a: &SemVer3, b: &SemVer3) -> Ordering {
    (a.0, a.1, a.2).cmp(&(b.0, b.1, b.2))
}

fn allows(version: &SemVer3, constraints: &[Constraint]) -> bool {
    constraints.iter().all(|c| match c {
        Constraint::Gte(v) => cmp3(version, v) != Ordering::Less,
        Constraint::Gt(v) => cmp3(version, v) == Ordering::Greater,
        Constraint::Lte(v) => cmp3(version, v) != Ordering::Greater,
        Constraint::Lt(v) => cmp3(version, v) == Ordering::Less,
        Constraint::Eq(v) => cmp3(version, v) == Ordering::Equal,
    })
}

pub fn satisfies(tag: &str, alternatives: &[Vec<Constraint>]) -> bool {
    let Some(version) = semver(tag) else {
        return false;
    };
    alternatives.iter().any(|set| allows(&version, set))
}

pub fn highest_matching(tags: &[String], spec: &str) -> Result<Option<String>, ResolverError> {
    let alternatives = parse_range(spec)?;
    Ok(highest_satisfying(tags, &alternatives))
}

pub fn highest_satisfying(tags: &[String], alternatives: &[Vec<Constraint>]) -> Option<String> {
    let mut best: Option<(&String, SemVer3)> = None;
    for tag in tags {
        let Some(version) = semver(tag) else { continue };
        if !allows_any(&version, alternatives) {
            continue;
        }
        if best
            .as_ref()
            .is_none_or(|(_, prior)| cmp3(&version, prior) == Ordering::Greater)
        {
            best = Some((tag, version));
        }
    }
    best.map(|(tag, _)| tag.clone())
}

fn allows_any(version: &SemVer3, alternatives: &[Vec<Constraint>]) -> bool {
    alternatives.iter().any(|set| allows(version, set))
}

#[derive(Debug, Clone)]
pub struct Declaration {
    pub name: String,
    pub provider: String,
    pub repository: Option<String>,
    pub host: Option<String>,
    pub original: Value,
}

pub fn classify(declaration: &Value) -> Result<DeclarationKind, ResolverError> {
    classify_for_provider(declaration, false)
}

pub fn classify_for_provider(
    declaration: &Value,
    gitlab: bool,
) -> Result<DeclarationKind, ResolverError> {
    let object = declaration
        .as_object()
        .ok_or_else(|| ResolverError::Invalid("declaration must be a JSON object".to_string()))?;
    if let Some(tag) = object.get("tag").filter(|v| {
        !v.is_null() && *v != &json_false() && *v != &Value::from("") && *v != &Value::from(0)
    }) {
        return Ok(DeclarationKind::Tag(value_text(tag)));
    }
    let version = object
        .get("version")
        .filter(|v| !v.is_null())
        .map(value_text);
    match version.as_deref().map(str::trim) {
        None | Some("") if gitlab => Ok(DeclarationKind::Highest),
        None | Some("") => Ok(DeclarationKind::Latest),
        Some(text) if text.eq_ignore_ascii_case("latest") => Ok(DeclarationKind::Latest),
        Some(text) if gitlab && text.eq_ignore_ascii_case("highest") => {
            Ok(DeclarationKind::Highest)
        }
        Some(text) if text.eq_ignore_ascii_case("4d") => {
            Ok(DeclarationKind::Anchor("runtime".to_string()))
        }
        Some(text) if text.to_ascii_lowercase().starts_with("4d:") => {
            Ok(DeclarationKind::Anchor(text[3..].to_string()))
        }
        Some(text) => {
            if tag_key(text).is_some() {
                Ok(DeclarationKind::Tag(text.to_string()))
            } else {
                Ok(DeclarationKind::Range(parse_range(text)?))
            }
        }
    }
}

fn json_false() -> Value {
    Value::Bool(false)
}

fn value_text(value: &Value) -> String {
    match value {
        Value::String(value) => value.clone(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        other => other.to_string(),
    }
}

pub fn tag_key(tag: &str) -> Option<(u64, u64, u64, u64)> {
    static TAG: OnceLock<Regex> = OnceLock::new();
    let regex = TAG.get_or_init(|| {
        Regex::new(r"^v?([0-9]+)(?:R([0-9]+))?(?:\.([0-9]+))?(?:\.([0-9]+))?$").unwrap()
    });
    let captures = regex.captures(tag)?;
    let number =
        |i| -> Option<u64> { captures.get(i).map_or(Some(0), |m| m.as_str().parse().ok()) };
    Some((number(1)?, number(2)?, number(3)?, number(4)?))
}

pub fn runtime_anchor(version: &str) -> Result<(String, u64), ResolverError> {
    static RUNTIME: OnceLock<Regex> = OnceLock::new();
    let regex = RUNTIME
        .get_or_init(|| Regex::new(r"^\s*([0-9]+)(?:\s*R([0-9]+))?(?:\.([0-9]+))?").unwrap());
    let caps = regex.captures(version).ok_or_else(|| {
        ResolverError::Invalid(format!("unrecognised runtime version {version:?}"))
    })?;
    let major = caps[1]
        .parse::<u64>()
        .map_err(|e| ResolverError::Invalid(e.to_string()))?;
    let minor = caps
        .get(3)
        .map_or(Ok(0), |m| m.as_str().parse::<u64>())
        .map_err(|e| ResolverError::Invalid(e.to_string()))?;
    let base = major
        .checked_mul(100)
        .ok_or_else(|| ResolverError::Invalid("runtime version overflow".into()))?;
    if let Some(r) = caps.get(2) {
        let r = r
            .as_str()
            .parse::<u64>()
            .map_err(|e| ResolverError::Invalid(e.to_string()))?;
        let code = r
            .checked_mul(10)
            .and_then(|r| base.checked_add(r))
            .ok_or_else(|| ResolverError::Invalid("runtime version overflow".into()))?;
        Ok((format!("{major}R{r}"), code))
    } else {
        Ok((
            major.to_string(),
            base.checked_add(minor.min(99))
                .ok_or_else(|| ResolverError::Invalid("runtime version overflow".into()))?,
        ))
    }
}

pub fn anchor_pick(tags: &[String], anchor: &str) -> Result<Option<String>, ResolverError> {
    static ANCHOR: OnceLock<Regex> = OnceLock::new();
    let regex = ANCHOR.get_or_init(|| Regex::new(r"^([0-9]+)(?:R([0-9]+))?$").unwrap());
    let captures = regex
        .captures(anchor)
        .ok_or_else(|| ResolverError::Invalid(format!("invalid 4D anchor {anchor:?}")))?;
    let major = captures[1]
        .parse::<u64>()
        .map_err(|e| ResolverError::Invalid(e.to_string()))?;
    let release = captures
        .get(2)
        .map(|r| r.as_str().parse::<u64>())
        .transpose()
        .map_err(|e| ResolverError::Invalid(e.to_string()))?;
    let keyed: Vec<_> = tags
        .iter()
        .filter_map(|tag| tag_key(tag).map(|key| (key, tag)))
        .collect();
    let chosen = keyed
        .iter()
        .filter(|(key, _)| key.0 == major && key.1 <= release.unwrap_or(0))
        .max()
        .or_else(|| keyed.iter().filter(|(key, _)| key.0 < major).max());
    Ok(chosen.map(|(_, tag)| (*tag).clone()))
}

pub fn anchor_allows(tag: &str, anchor: &str) -> bool {
    static ANCHOR: OnceLock<Regex> = OnceLock::new();
    let regex = ANCHOR.get_or_init(|| Regex::new(r"^([0-9]+)(?:R([0-9]+))?$").unwrap());
    let Some(captures) = regex.captures(anchor) else {
        return false;
    };
    let Some((major, release, _, _)) = tag_key(tag) else {
        return false;
    };
    let Ok(wanted_major) = captures[1].parse::<u64>() else {
        return false;
    };
    let wanted_release = match captures.get(2) {
        Some(value) => match value.as_str().parse::<u64>() {
            Ok(value) => value,
            Err(_) => return false,
        },
        None => 0,
    };
    major < wanted_major || (major == wanted_major && release <= wanted_release)
}

#[derive(Debug, Clone)]
pub enum DeclarationKind {
    Tag(String),
    Latest,
    Highest,
    Anchor(String),
    Range(Vec<Vec<Constraint>>),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tags() -> Vec<String> {
        [
            "20.0.1", "20.0.3", "20.0.23", "20.1.0", "21.0", "21.5", "21R2", "21R5", "21R5.1",
            "21R6", "22.0",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect()
    }

    #[test]
    fn range_operators_match_reference_examples() {
        let cases = [
            ("^20.0.0", "20.1.0"),
            ("~20.0.0", "20.0.23"),
            ("20.0.*", "20.0.23"),
            ("20.*", "20.1.0"),
            ("20.0.1 - 20.0.3", "20.0.3"),
            ("<20.0.3 || >=22", "22.0"),
            ("*", "22.0"),
            (">21.5", "22.0"),
        ];
        for (range, expected) in cases {
            assert_eq!(
                highest_matching(&tags(), range).unwrap().as_deref(),
                Some(expected),
                "{range}"
            );
        }
    }

    #[test]
    fn r_tags_never_satisfy_semver_ranges() {
        let range = parse_range(">=21").unwrap();
        assert!(!satisfies("21R5", &range));
    }

    #[test]
    fn classify_keeps_tag_and_range_categories() {
        assert!(matches!(
            classify(&serde_json::json!({"tag":"21.3"})).unwrap(),
            DeclarationKind::Tag(_)
        ));
        assert!(matches!(
            classify(&serde_json::json!({"version":"latest"})).unwrap(),
            DeclarationKind::Latest
        ));
        assert!(matches!(
            classify(&serde_json::json!({"version":"^20.0.0"})).unwrap(),
            DeclarationKind::Range(_)
        ));
    }

    #[test]
    fn reference_anchor_selection_and_runtime_versions() {
        assert_eq!(runtime_anchor("21R5.1").unwrap(), ("21R5".into(), 2150));
        assert_eq!(runtime_anchor("21.2").unwrap(), ("21".into(), 2102));
        assert!(runtime_anchor("bad").is_err());
        for (anchor, expected) in [("21", "21.5"), ("21R5", "21R5.1"), ("21R3", "21R2")] {
            assert_eq!(
                anchor_pick(&tags(), anchor).unwrap().as_deref(),
                Some(expected)
            );
        }
        assert_eq!(
            anchor_pick(&["20.0.3".into(), "20.0.23".into(), "21R2".into()], "21")
                .unwrap()
                .as_deref(),
            Some("20.0.23")
        );
        assert_eq!(
            anchor_pick(&["21.5".into()], "21R5").unwrap().as_deref(),
            Some("21.5")
        );
        assert!(anchor_pick(&tags(), "21r5").is_err());
    }

    #[test]
    fn wildcard_tilde_and_spaced_comparators_match_reference() {
        let cases = [
            ("~20", "20.1.0"),
            ("v20.0.*", "20.0.23"),
            (">= 20.0.3 < 20.0.23", "20.0.3"),
            ("<=*", "22.0"),
            ("20.0.1 \u{2013} 20.0.3", "20.0.3"),
        ];
        for (range, expected) in cases {
            assert_eq!(
                highest_matching(&tags(), range).unwrap().as_deref(),
                Some(expected),
                "{range}"
            );
        }
        assert!(parse_range("1.x.invalid").is_err());
        assert!(!satisfies("+21.0", &parse_range("*").unwrap()));
        assert_eq!(
            highest_matching(&["v1.0".into(), "1.0".into()], "*")
                .unwrap()
                .as_deref(),
            Some("v1.0")
        );
    }

    #[test]
    fn classify_matches_provider_specific_reference_rules() {
        assert!(matches!(
            classify_for_provider(&serde_json::json!({}), true).unwrap(),
            DeclarationKind::Highest
        ));
        assert!(matches!(
            classify_for_provider(&serde_json::json!({"version":" highest "}), true).unwrap(),
            DeclarationKind::Highest
        ));
        assert!(classify(&serde_json::json!({"version":"highest"})).is_err());
        assert!(
            matches!(classify(&serde_json::json!({"tag":"","version":" 21.3 "})).unwrap(), DeclarationKind::Tag(tag) if tag == "21.3")
        );
        assert!(classify(&serde_json::json!({"version":"21r5"})).is_err());
    }
}
