use dependencies_cli::{
    graph::{self, GraphError, GraphSource, Node},
    resolver::{self, DeclarationKind},
};
use serde_json::{json, Map, Value};
use std::process::Command;

fn reference() -> Value {
    let path = std::env::var("DEPENDENCIES_REFERENCE")
        .expect("set DEPENDENCIES_REFERENCE to the reference action directory");
    let script = r#"
import importlib.util, json, pathlib, sys
root = pathlib.Path(sys.argv[1])
sys.path.insert(0, str(root))
spec = importlib.util.spec_from_file_location('reference_tests', root / 'tests' / 'test_fetch_dependencies.py')
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)
print(json.dumps({'combinations': module.Manager.COMBINATIONS, 'sequences': module.Manager.SEQUENCES}))
"#;
    let output = Command::new("python3")
        .args(["-c", script, &path])
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run reference fixture reader");
    assert!(
        output.status.success(),
        "reference reader failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("reference fixture JSON")
}

struct FakeGraph {
    specs: Vec<Value>,
}

impl GraphSource for FakeGraph {
    fn resolve(
        &mut self,
        name: &str,
        declaration: &Value,
        selected_tag: Option<&str>,
        _parent: Option<&Value>,
    ) -> Result<Node, GraphError> {
        if let Some(index) = ["x", "y", "z"].iter().position(|parent| *parent == name) {
            return Ok(Node {
                tag: Some(format!("{}", index + 1)),
                children: json!({"h": self.specs[index]}).as_object().unwrap().clone(),
            });
        }
        let tags = vec!["20.0.1".to_string(), "20.0.3".to_string()];
        let tag = if let Some(tag) = selected_tag {
            Some(tag.to_string())
        } else {
            match resolver::classify(declaration)
                .map_err(|error| GraphError::fatal(error.to_string()))?
            {
                DeclarationKind::Tag(tag) => Some(tag),
                DeclarationKind::Latest => tags.last().cloned(),
                DeclarationKind::Range(constraints) => {
                    resolver::highest_satisfying(&tags, &constraints)
                }
                DeclarationKind::Anchor(_) => resolver::anchor_pick(&tags, "20")
                    .map_err(|error| GraphError::fatal(error.to_string()))?,
                DeclarationKind::Highest => None,
            }
        };
        Ok(Node {
            tag,
            children: Map::new(),
        })
    }

    fn releases(
        &mut self,
        _name: &str,
        _repository: &str,
        _declarations: &[Value],
    ) -> Result<Vec<String>, GraphError> {
        Ok(vec!["20.0.1".into(), "20.0.3".into()])
    }
    fn latest(
        &mut self,
        _name: &str,
        _repository: &str,
        _declarations: &[Value],
    ) -> Result<String, GraphError> {
        Ok("20.0.3".into())
    }
}

fn graph_case(specs: &[Value], expected_tag: &str, expected_conflict: bool, label: &str) {
    let mut declarations = Map::new();
    let mut children = Vec::new();
    for (index, spec) in specs.iter().enumerate() {
        let name = ["x", "y", "z"][index];
        declarations.insert(
            name.into(),
            json!({"github":"o/parent", "tag":format!("{}",index+1)}),
        );
        let mut spec = spec.as_object().unwrap().clone();
        spec.insert("github".into(), json!("o/h"));
        children.push(Value::Object(spec));
    }
    let mut source = FakeGraph { specs: children };
    let graph = graph::resolve(&mut source, &declarations, Some("20")).unwrap();
    let shared = graph
        .entries
        .iter()
        .find(|entry| entry.name == "h")
        .unwrap();
    assert_eq!(shared.node.tag.as_deref(), Some(expected_tag), "{label}");
    assert_eq!(shared.conflict.is_some(), expected_conflict, "{label}");
    assert_eq!(
        graph.entries.iter().filter(|entry| entry.disabled).count(),
        if expected_conflict { specs.len() } else { 0 },
        "{label}"
    );
}

#[test]
#[ignore = "requires an external checkout of the reference implementation"]
fn graph_matches_reference_conflict_matrices() {
    let fixtures = reference();
    for (name, entry) in fixtures["combinations"].as_object().unwrap() {
        let items = entry.as_array().unwrap();
        graph_case(
            &items[..2],
            items[2].as_str().unwrap(),
            items[4].as_bool().unwrap(),
            name,
        );
    }
    for (name, entry) in fixtures["sequences"].as_object().unwrap() {
        let items = entry.as_array().unwrap();
        graph_case(
            items[0].as_array().unwrap(),
            items[1].as_str().unwrap(),
            items[3].as_bool().unwrap(),
            name,
        );
    }
}

#[test]
#[ignore = "requires an external checkout of the reference implementation"]
fn version_selection_matches_reference() {
    let path = std::env::var("DEPENDENCIES_REFERENCE").expect("set DEPENDENCIES_REFERENCE");
    let script = r#"
import json, sys
sys.path.insert(0, sys.argv[1])
import fetch_dependencies as fd
tags = ['20.0.1','20.0.3','20.0.23','20.1.0','21.0','21.5','21R2','21R5','21R5.1','21R6','22.0']
specs = ['^20.0.0','~20.0.0','20.0.*','20.*','>=20.0.3 <20.0.23','20.0.1 - 20.0.3','20.0.1 – 20.0.3','<20.0.3 || >=22','*','>21.5','^23.0.0']
def pick(spec):
    hits = [tag for tag in tags if fd.satisfies(tag, fd.parse_range(spec))]
    return max(hits, key=fd._semver) if hits else None
print(json.dumps({'tags':tags, 'ranges':{spec:pick(spec) for spec in specs}, 'anchors':{anchor:fd.anchor_pick(tags,anchor) for anchor in ['21','21R5','21R3']}}))
"#;
    let output = Command::new("python3")
        .args(["-c", script, &path])
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "reference reader failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let fixture: Value = serde_json::from_slice(&output.stdout).unwrap();
    let tags: Vec<_> = fixture["tags"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap().to_string())
        .collect();
    for (spec, expected) in fixture["ranges"].as_object().unwrap() {
        assert_eq!(
            resolver::highest_matching(&tags, spec).unwrap().as_deref(),
            expected.as_str(),
            "{spec}"
        );
    }
    for (anchor, expected) in fixture["anchors"].as_object().unwrap() {
        assert_eq!(
            resolver::anchor_pick(&tags, anchor).unwrap().as_deref(),
            expected.as_str(),
            "{anchor}"
        );
    }
}
