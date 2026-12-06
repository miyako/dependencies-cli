use crate::resolver::{
    anchor_allows, anchor_pick, classify, highest_satisfying, satisfies, DeclarationKind,
};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet, VecDeque};

#[derive(Debug, Clone)]
pub struct GraphError {
    pub code: &'static str,
    pub message: String,
    pub fatal: bool,
}

impl GraphError {
    pub fn incomplete(message: impl Into<String>) -> Self {
        Self {
            code: "resolution_failed",
            message: message.into(),
            fatal: false,
        }
    }
    pub fn fatal(message: impl Into<String>) -> Self {
        Self {
            code: "invalid_input",
            message: message.into(),
            fatal: true,
        }
    }

    pub fn with_code(mut self, code: &'static str) -> Self {
        self.code = code;
        self
    }
}

impl From<&str> for GraphError {
    fn from(message: &str) -> Self {
        Self::incomplete(message)
    }
}

impl From<String> for GraphError {
    fn from(message: String) -> Self {
        Self::incomplete(message)
    }
}

impl std::fmt::Display for GraphError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

/// Supplies already-normalised dependency declarations and release data.
/// Implementations must not install or download archives.
pub trait GraphSource {
    fn begin_pass(&mut self) {}
    fn resolve(
        &mut self,
        name: &str,
        declaration: &Value,
        selected_tag: Option<&str>,
        parent_declaration: Option<&Value>,
    ) -> Result<Node, GraphError>;
    fn releases(
        &mut self,
        name: &str,
        repository: &str,
        declarations: &[Value],
    ) -> Result<Vec<String>, GraphError>;
    fn latest(
        &mut self,
        name: &str,
        repository: &str,
        declarations: &[Value],
    ) -> Result<String, GraphError>;
}

#[derive(Debug, Clone)]
pub struct Node {
    pub tag: Option<String>,
    pub children: Map<String, Value>,
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub name: String,
    pub declaration: Value,
    pub primary: bool,
    pub node: Node,
    pub conflict: Option<String>,
    pub disabled: bool,
    pub error: Option<GraphError>,
}

#[derive(Debug, Default)]
pub struct Graph {
    pub entries: Vec<Entry>,
    pub warnings: Vec<String>,
}

fn kind(spec: &Value, runtime_anchor: Option<&str>) -> Result<DeclarationKind, GraphError> {
    match classify(spec).map_err(|e| GraphError::fatal(e.to_string()))? {
        DeclarationKind::Anchor(value) if value == "runtime" => runtime_anchor
            .map(|anchor| DeclarationKind::Anchor(anchor.to_string()))
            .ok_or_else(|| GraphError::incomplete("\"version\": \"4d\" needs the runtime version")),
        other => Ok(other),
    }
}

fn allows(kind: &DeclarationKind, tag: &str) -> bool {
    match kind {
        DeclarationKind::Latest => true,
        DeclarationKind::Tag(value) => value == tag,
        DeclarationKind::Range(constraints) => satisfies(tag, constraints),
        DeclarationKind::Anchor(anchor) => anchor_allows(tag, anchor),
        DeclarationKind::Highest => false,
    }
}

fn github(spec: &Value) -> Option<&str> {
    spec.get("github")
        .and_then(Value::as_str)
        .filter(|repo| !repo.is_empty())
}

fn explicit_tag(spec: &Value) -> bool {
    spec.get("tag")
        .and_then(Value::as_str)
        .is_some_and(|tag| !tag.is_empty())
}

fn combined(
    source: &mut impl GraphSource,
    name: &str,
    specs: &[Value],
    runtime_anchor: Option<&str>,
) -> Result<(Option<String>, Option<String>), GraphError> {
    let repo = github(&specs[0])
        .ok_or_else(|| GraphError::incomplete(format!("{name}: missing GitHub repository")))?
        .trim_matches('/');
    if specs
        .iter()
        .any(|spec| github(spec).map(|r| r.trim_matches('/')) != Some(repo))
    {
        return Err(GraphError::incomplete(format!(
            "{name}: secondary declarations name different repositories"
        )));
    }
    let mut releases: Option<Vec<String>> = None;
    let mut state = kind(&specs[0], runtime_anchor)?;
    let keep = explicit_tag(&specs[0]);
    let mut selected: Option<String> = None;
    let mut conflict = None;
    for spec in &specs[1..] {
        let other = kind(spec, runtime_anchor)?;
        let meet = if matches!(state, DeclarationKind::Latest)
            || matches!(other, DeclarationKind::Latest)
        {
            true
        } else if let DeclarationKind::Tag(tag) = &state {
            allows(&other, tag)
        } else if let DeclarationKind::Tag(tag) = &other {
            allows(&state, tag)
        } else {
            if releases.is_none() {
                releases = Some(source.releases(name, repo, specs)?);
            }
            releases
                .as_ref()
                .unwrap()
                .iter()
                .any(|tag| allows(&state, tag) && allows(&other, tag))
        };
        if !meet {
            if conflict.is_none() {
                conflict = Some(format!(
                    "secondary dependency {name} has incompatible declarations"
                ));
            }
            continue;
        }
        if keep || selected.is_some() || explicit_tag(spec) {
            continue;
        }
        if releases.is_none() {
            releases = Some(source.releases(name, repo, specs)?);
        }
        let constraints: Vec<_> = [&state, &other]
            .into_iter()
            .filter(|item| !matches!(item, DeclarationKind::Latest))
            .collect();
        let latest = if constraints.len() < 2 {
            Some(source.latest(name, repo, specs)?)
        } else {
            None
        };
        let pool: Vec<String> = releases
            .as_ref()
            .unwrap()
            .iter()
            .filter(|tag| {
                constraints.iter().all(|item| allows(item, tag))
                    && latest.as_ref().is_none_or(|latest| *tag == latest)
            })
            .cloned()
            .collect();
        let chosen = if let Some(anchor) = constraints.iter().find_map(|item| match item {
            DeclarationKind::Anchor(anchor) => Some(anchor),
            _ => None,
        }) {
            anchor_pick(&pool, anchor).map_err(|e| GraphError::fatal(e.to_string()))?
        } else {
            highest_satisfying(&pool, &[Vec::new()]).or_else(|| pool.first().cloned())
        };
        if let Some(tag) = chosen {
            state = DeclarationKind::Tag(tag.clone());
            selected = Some(tag);
        }
    }
    Ok((selected, conflict))
}

/// Resolves breadth-first and repeats when differing secondary declarations
/// change a selected version, matching the reference's 64-pass guard.
pub fn resolve(
    source: &mut impl GraphSource,
    primary: &Map<String, Value>,
    runtime_anchor: Option<&str>,
) -> Result<Graph, String> {
    let mut combinations: HashMap<String, Vec<Value>> = HashMap::new();
    for _ in 0..64 {
        source.begin_pass();
        let mut graph = Graph::default();
        let mut positions = HashMap::<String, usize>::new();
        let mut declarers = HashMap::<String, Vec<String>>::new();
        let mut queue: VecDeque<(String, Value, bool, Option<String>)> = primary
            .iter()
            .map(|(name, spec)| (name.clone(), spec.clone(), true, None))
            .collect();
        let mut restart = false;
        while let Some((name, spec, is_primary, parent)) = queue.pop_front() {
            if let Some(parent) = &parent {
                let parents = declarers.entry(name.clone()).or_default();
                if !parents.contains(parent) {
                    parents.push(parent.clone());
                }
            }
            if let Some(&index) = positions.get(&name) {
                let previous = &graph.entries[index];
                if let Some(specs) = combinations.get_mut(&name) {
                    if spec.is_object() && !specs.contains(&spec) {
                        specs.push(spec);
                        restart = true;
                        break;
                    }
                } else if !is_primary
                    && !previous.primary
                    && spec.is_object()
                    && spec != previous.declaration
                {
                    if github(&spec).is_some() && github(&previous.declaration).is_some() {
                        combinations.insert(name, vec![previous.declaration.clone(), spec]);
                        restart = true;
                        break;
                    }
                    graph.warnings.push(format!(
                        "{name}: differing secondary non-GitHub declaration; first is kept"
                    ));
                }
                continue;
            }
            let (declaration, selected, conflict, combine_error) = if !is_primary {
                if let Some(specs) = combinations.get(&name) {
                    match combined(source, &name, specs, runtime_anchor) {
                        Ok((tag, conflict)) => (specs[0].clone(), tag, conflict, None),
                        Err(error) => (specs[0].clone(), None, None, Some(error)),
                    }
                } else {
                    (spec, None, None, None)
                }
            } else {
                (spec, None, None, None)
            };
            let parent_declaration = parent
                .as_ref()
                .and_then(|parent| positions.get(parent))
                .map(|index| &graph.entries[*index].declaration);
            let resolved = if let Some(error) = combine_error {
                Err(error)
            } else {
                source.resolve(&name, &declaration, selected.as_deref(), parent_declaration)
            };
            let (node, error) = match resolved {
                Ok(node) => (node, None),
                Err(error) => (
                    Node {
                        tag: None,
                        children: Map::new(),
                    },
                    Some(error),
                ),
            };
            for (child, child_spec) in &node.children {
                queue.push_back((child.clone(), child_spec.clone(), false, Some(name.clone())));
            }
            positions.insert(name.clone(), graph.entries.len());
            graph.entries.push(Entry {
                name,
                declaration,
                primary: is_primary,
                node,
                conflict,
                disabled: false,
                error,
            });
        }
        if restart {
            continue;
        }
        let conflicts: HashSet<_> = graph
            .entries
            .iter()
            .filter(|entry| entry.conflict.is_some())
            .map(|entry| entry.name.clone())
            .collect();
        for conflict in conflicts {
            if let Some(parents) = declarers.get(&conflict) {
                for parent in parents {
                    if let Some(index) = positions.get(parent) {
                        graph.entries[*index].disabled = true;
                    }
                }
            }
        }
        return Ok(graph);
    }
    Err("secondary dependency conflicts did not settle after 64 passes".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[derive(Default)]
    struct Fake {
        releases: HashMap<String, Vec<String>>,
        children: HashMap<(String, String), Map<String, Value>>,
    }

    impl GraphSource for Fake {
        fn resolve(
            &mut self,
            _name: &str,
            declaration: &Value,
            selected_tag: Option<&str>,
            _parent_declaration: Option<&Value>,
        ) -> Result<Node, GraphError> {
            let Some(repo) = github(declaration) else {
                return Ok(Node {
                    tag: None,
                    children: Map::new(),
                });
            };
            let versions = self
                .releases
                .get(repo)
                .ok_or_else(|| format!("{repo} not found"))?;
            let tag = match selected_tag {
                Some(tag) => tag.to_string(),
                None => match kind(declaration, Some("21"))? {
                    DeclarationKind::Tag(tag) => tag,
                    DeclarationKind::Range(range) => {
                        highest_satisfying(versions, &range).ok_or("no match")?
                    }
                    DeclarationKind::Latest => versions.last().ok_or("no release")?.clone(),
                    DeclarationKind::Anchor(anchor) => anchor_pick(versions, &anchor)
                        .map_err(|e| e.to_string())?
                        .ok_or("no match")?,
                    DeclarationKind::Highest => return Err("unsupported".into()),
                },
            };
            Ok(Node {
                children: self
                    .children
                    .get(&(repo.to_string(), tag.clone()))
                    .cloned()
                    .unwrap_or_default(),
                tag: Some(tag),
            })
        }
        fn releases(
            &mut self,
            _name: &str,
            repository: &str,
            _declarations: &[Value],
        ) -> Result<Vec<String>, GraphError> {
            self.releases
                .get(repository)
                .cloned()
                .ok_or_else(|| "not found".into())
        }
        fn latest(
            &mut self,
            _name: &str,
            repository: &str,
            _declarations: &[Value],
        ) -> Result<String, GraphError> {
            self.releases
                .get(repository)
                .and_then(|v| v.last())
                .cloned()
                .ok_or_else(|| "not found".into())
        }
    }

    fn deps(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    fn setup(first: Value, second: Value) -> (Fake, Map<String, Value>) {
        let mut fake = Fake::default();
        fake.releases
            .insert("o/parents".into(), vec!["1".into(), "2".into()]);
        fake.releases
            .insert("o/child".into(), vec!["1.0.1".into(), "1.0.3".into()]);
        fake.children.insert(
            ("o/parents".into(), "1".into()),
            deps(json!({"child":first})),
        );
        fake.children.insert(
            ("o/parents".into(), "2".into()),
            deps(json!({"child":second})),
        );
        let primary = deps(
            json!({"a":{"github":"o/parents","tag":"1"}, "b":{"github":"o/parents","tag":"2"}}),
        );
        (fake, primary)
    }

    #[test]
    fn compatible_secondary_ranges_restart_and_follow_final_tag_children() {
        let (mut fake, primary) = setup(
            json!({"github":"o/child","version":"^1.0.0"}),
            json!({"github":"o/child","version":"<1.0.3"}),
        );
        fake.releases.insert("o/leaf".into(), vec!["1".into()]);
        fake.children.insert(
            ("o/child".into(), "1.0.1".into()),
            deps(json!({"leaf":{"github":"o/leaf","tag":"1"}})),
        );
        let graph = resolve(&mut fake, &primary, None).unwrap();
        assert_eq!(
            graph
                .entries
                .iter()
                .map(|e| e.name.as_str())
                .collect::<Vec<_>>(),
            ["a", "b", "child", "leaf"]
        );
        assert_eq!(graph.entries[2].node.tag.as_deref(), Some("1.0.1"));
        assert!(graph
            .entries
            .iter()
            .all(|e| !e.disabled && e.conflict.is_none()));
    }

    #[test]
    fn conflicting_secondary_tags_keep_first_and_disable_declarers() {
        let (mut fake, primary) = setup(
            json!({"github":"o/child","tag":"1.0.1"}),
            json!({"github":"o/child","tag":"1.0.3"}),
        );
        let graph = resolve(&mut fake, &primary, None).unwrap();
        assert_eq!(graph.entries[2].node.tag.as_deref(), Some("1.0.1"));
        assert!(graph.entries[2].conflict.is_some());
        assert!(graph.entries[0].disabled && graph.entries[1].disabled);
        assert!(!graph.entries[2].disabled);
    }

    #[test]
    fn direct_declaration_wins_and_cycles_terminate() {
        let (mut fake, mut primary) = setup(
            json!({"github":"o/child","tag":"1.0.1"}),
            json!({"github":"o/child","tag":"1.0.3"}),
        );
        primary.insert("child".into(), json!({"github":"o/child","tag":"1.0.3"}));
        fake.children.insert(
            ("o/child".into(), "1.0.3".into()),
            deps(json!({"a":{"github":"o/parents","tag":"1"}})),
        );
        let graph = resolve(&mut fake, &primary, None).unwrap();
        assert_eq!(graph.entries.len(), 3);
        assert_eq!(graph.entries[2].node.tag.as_deref(), Some("1.0.3"));
        assert!(graph
            .entries
            .iter()
            .all(|entry| entry.conflict.is_none() && !entry.disabled));
    }
}
